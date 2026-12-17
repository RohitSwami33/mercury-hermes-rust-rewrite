use super::*;
use crate::{Config, History, ToolCall, Turn};
use axum::{
    Json, Router,
    extract::State,
    response::sse::{Event as Packet, Sse},
    routing::post,
};
use std::{
    convert::Infallible,
    fs,
    sync::{Arc, Mutex},
};
use tokio::time::timeout;

#[derive(Clone, Default)]
struct Server {
    seen: Arc<Mutex<Vec<Value>>>,
    committed: Arc<tokio::sync::Notify>,
}

fn tool(id: &str, name: &str, arguments: Value) -> Value {
    json!({"delta":{"tool_calls":[{"index":0,"id":id,"type":"function",
        "function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":"tool_calls"})
}

async fn respond(
    State(server): State<Server>,
    Json(body): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = Result<Packet, Infallible>>> {
    let messages = body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let prompt = last["content"].as_str().unwrap_or_default();
    let in_child = messages.iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.starts_with("You are a subagent"))
    });
    if in_child {
        server.seen.lock().unwrap().push(body["messages"].clone());
    }
    let mut choice = if in_child && last["role"] == "tool" {
        server.committed.notify_one();
        std::future::pending::<Value>().await
    } else if in_child && prompt.starts_with("You are a subagent") {
        tool("read-1", "read_file", json!({"path":"evidence.txt"}))
    } else if in_child {
        json!({"delta":{"content":"Recovered from the saved step"},"finish_reason":"stop"})
    } else if prompt == "start" {
        tool(
            "spawn-1",
            "delegate_task",
            json!({"background":true,
            "tasks":[{"goal":"report the evidence", "context":"original owner"}]}),
        )
    } else if let Some(id) = prompt.strip_prefix("continue ") {
        tool(
            "resume-1",
            "delegate_task",
            json!({"action":"continue","id":id}),
        )
    } else {
        json!({"delta":{"content":"parent done"},"finish_reason":"stop"})
    };
    choice["index"] = json!(0);
    Sse::new(futures_util::stream::iter([
        Ok(Packet::default().data(json!({"choices":[choice]}).to_string())),
        Ok(Packet::default().data("[DONE]")),
    ]))
}

fn settings(root: &std::path::Path, auto_resume: bool) {
    fs::write(
        root.join("agent-settings.json"),
        json!({
            "delegation":{"auto_resume":auto_resume,"roles":{"default":{
                "allow_background":true,"terminal_tools":false,"mcp_tools":false,"memory_tool":false
            }}}
        })
        .to_string(),
    )
    .unwrap();
}

async fn turn(session: &mut Session, config: &Config, prompt: &str) {
    let (events, _rx) = async_channel::unbounded();
    timeout(
        Duration::from_secs(15),
        session.turn(
            config.clone(),
            prompt.into(),
            events,
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn blocked_reopens(root: &std::path::Path, config: &Config, original: &Progress) {
    let folder = root.join("worktree");
    let parent = root.join("sessions").join("owner");
    let prompt = format!("continue {}", original.id);
    for (change, message) in [
        ("account", "provider"),
        ("permission", "foreground"),
        ("folder", "workspace"),
    ] {
        let mut active = config.clone();
        match change {
            "account" => active.api_key = "other-account".into(),
            "permission" => fs::write(
                root.join("agent-settings.json"),
                r#"{"delegation":{"roles":{"default":{"allow_background":false}}}}"#,
            )
            .unwrap(),
            "folder" => {
                fs::rename(&folder, root.join("saved")).unwrap();
                fs::create_dir(&folder).unwrap();
            }
            _ => unreachable!(),
        }
        let mut owner = Session::open_for_profile(&parent, Some(&folder), root).unwrap();
        turn(&mut owner, &active, &prompt).await;
        let controls = owner.delegation_controls();
        timeout(Duration::from_secs(10), controls.wait_idle())
            .await
            .unwrap();
        let rows = controls.list(None);
        assert_eq!(rows[0].status, "interrupted", "{rows:?}");
        assert!(
            rows[0].summary.as_deref().unwrap().contains(message),
            "{rows:?}"
        );
        assert_eq!(outcome(&rows[0])["recovered"], false);
        assert_eq!(
            crate::read_history(&original.session_dir)
                .unwrap()
                .turns
                .len(),
            1
        );
        settings(root, false);
    }
    fs::remove_dir(&folder).unwrap();
    fs::rename(root.join("saved"), &folder).unwrap();
}

async fn reopen(automatic: bool) {
    let server = Server::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        api_key: "fixture-route-key".into(),
        model: "local-model".into(),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(respond))
        .with_state(server.clone());
    let service = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
    let folder = root.join("worktree");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("evidence.txt"), "original-evidence").unwrap();
    let parent = root.join("sessions").join("owner");
    let open = || Session::open_for_profile(&parent, Some(&folder), root).unwrap();
    settings(root, automatic);
    let mut first = open();
    let controls = first.delegation_controls();
    turn(&mut first, &config, "start").await;
    timeout(Duration::from_secs(10), server.committed.notified())
        .await
        .unwrap_or_else(|_| panic!("no saved step: {:?}", controls.list(None)));
    controls.interrupt_all();
    timeout(Duration::from_secs(10), controls.wait_idle())
        .await
        .unwrap();
    let rows = controls.list(None);
    assert_eq!(rows.len(), 1);
    let original = &rows[0];
    assert_eq!(original.status, "interrupted", "{original:?}");
    assert_eq!(original.tool_count, 1);
    drop(first);
    drop(controls);
    assert!(
        !fs::read_to_string(parent.join("delegations.json"))
            .unwrap()
            .contains("fixture-route-key")
    );
    fs::write(folder.join("evidence.txt"), "replacement-evidence").unwrap();
    if !automatic {
        blocked_reopens(root, &config, original).await;
    }
    let mut next = open();
    let controls = next.delegation_controls();
    let before = controls.list(None);
    turn(&mut next, &config, "inspect").await;
    if !automatic {
        assert_eq!(controls.list(None), before);
        turn(&mut next, &config, &format!("continue {}", original.id)).await;
    }
    timeout(Duration::from_secs(10), controls.wait_idle())
        .await
        .unwrap();
    let rows = controls.list(None);
    assert_eq!(rows.len(), 1);
    let result = &rows[0];
    assert_eq!(result.status, "completed", "{result:?}");
    assert_eq!(result.id, original.id);
    assert_eq!(result.delegation_id, original.delegation_id);
    assert_eq!(result.session_dir, original.session_dir);
    assert_eq!(result.started_at, original.started_at);
    assert_eq!(
        result.summary.as_deref(),
        Some("Recovered from the saved step")
    );
    assert_eq!(result.tool_count, 1);
    assert_eq!(
        outcome(result)["resume_attempts"],
        if automatic { 1 } else { 4 }
    );
    assert_eq!(outcome(result)["recovered"], true);
    let saved = crate::read_history(&result.session_dir).unwrap();
    assert_eq!(saved.turns.len(), 2);
    assert_eq!(saved.turns[0].status, Status::Interrupted);
    assert_eq!(saved.turns[1].status, Status::Complete);
    turn(&mut next, &config, &format!("continue {}", original.id)).await;
    assert_eq!(controls.list(None), rows);
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let final_request = seen[2].to_string();
    assert!(final_request.contains("original owner"));
    assert!(
        final_request.contains("original-evidence"),
        "{final_request}"
    );
    assert!(!final_request.contains("replacement-evidence"));
    service.abort();
}

#[tokio::test]
async fn explicit_continuation_reopens_the_child_once() {
    reopen(false).await;
}

#[tokio::test]
async fn automatic_continuation_uses_the_same_committed_read() {
    reopen(true).await;
}

fn interrupted() -> (tempfile::TempDir, DelegationControls, Progress) {
    let root = tempfile::tempdir().unwrap();
    let old = DelegationControls::open(root.path()).unwrap();
    let row = Progress {
        id: "child".into(),
        status: "queued".into(),
        background: true,
        recovery: Some(Recovery::new([42; 32])),
        ..Default::default()
    };
    old.enqueue(&[row], &CancellationToken::new()).unwrap();
    drop(old);
    let controls = DelegationControls::open(root.path()).unwrap();
    let mut candidates = controls.candidates();
    assert_eq!(candidates.len(), 1);
    (root, controls, candidates.pop().unwrap())
}

#[tokio::test]
async fn parent_stop_fences_both_sides_of_a_claim_and_retains_late_results() {
    for late in ["completed", "failed"] {
        let (root, ledger, mut job) = interrupted();
        let parent = CancellationToken::new();
        let token = ledger.resume(&mut job, true, &parent).unwrap();
        assert!(ledger.start(&mut job, 1, &token).await.unwrap());
        assert_eq!(ledger.stop_automatic_resume().unwrap(), 1);
        assert!(token.is_cancelled());
        assert!(!parent.is_cancelled());
        job.status = late.into();
        job.summary = Some(format!("late {late}"));
        let result = ledger.finish(job.clone()).unwrap();
        assert_eq!(result.status, "interrupted");
        assert_eq!(
            outcome(&result)["last_stopped_outcome"],
            format!("late {late}")
        );
        assert_eq!(outcome(&result)["recovered"], false);
        assert_eq!(outcome(&result)["stopped"], true);
        assert!(ledger.finish(job.clone()).is_err());
        drop(ledger);
        settings(root.path(), false);
        settings(root.path(), true);
        let reopened = DelegationControls::open(root.path()).unwrap();
        assert!(reopened.candidates().is_empty());
        let mut retry = reopened.list(None).pop().unwrap();
        assert!(reopened.resume(&mut retry, true, &parent).is_err());
        let live = reopened.resume(&mut retry, false, &parent).unwrap();
        assert!(!live.is_cancelled());
        assert!(reopened.finish(job).is_err());
        assert!(reopened.has_running_jobs());
        retry.status = "completed".into();
        let settled = reopened.finish(retry).unwrap();
        assert_eq!(
            outcome(&settled)["last_stopped_outcome"],
            format!("late {late}")
        );
        assert_eq!(outcome(&settled)["recovered"], true);
        assert_eq!(outcome(&settled)["resume_attempts"], 2);
    }
}

#[test]
fn stop_before_claim_or_shutdown_cannot_be_undone_by_reopening() {
    let (root, ledger, mut pending) = interrupted();
    assert_eq!(ledger.stop_automatic_resume().unwrap(), 1);
    assert!(
        ledger
            .resume(&mut pending, true, &CancellationToken::new())
            .is_err()
    );
    drop(ledger);
    let ledger = DelegationControls::open(root.path()).unwrap();
    assert!(ledger.candidates().is_empty());
    let mut stopped = ledger.list(None).pop().unwrap();
    assert_eq!(outcome(&stopped)["stopped"], true);
    assert!(
        ledger
            .resume(&mut stopped, true, &CancellationToken::new())
            .is_err()
    );
    ledger
        .resume(&mut stopped, false, &CancellationToken::new())
        .unwrap();
    assert_eq!(ledger.cancel(Some("child")).unwrap(), 1);
    // The service is lost before the cancelled worker can write a result.
    drop(ledger);
    let ledger = DelegationControls::open(root.path()).unwrap();
    assert!(ledger.candidates().is_empty());
    assert_eq!(ledger.list(None)[0].status, "interrupted");
    assert_eq!(outcome(&ledger.list(None)[0])["stopped"], true);
}

fn step(name: &str, result_id: Option<&str>) -> History {
    let mut entries = vec![Entry::Assistant {
        text: String::new(),
        continuation: None,
        calls: vec![ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: "{}".into(),
        }],
    }];
    if let Some(id) = result_id {
        entries.push(Entry::Tool {
            id: id.into(),
            name: name.into(),
            approved: true,
            content: None,
            result: if name == "read_file" {
                "read".into()
            } else {
                r#"{"status":"unknown"}"#.into()
            },
        });
    }
    let mut history = History::default();
    history.turns.push(Turn {
        status: Status::Interrupted,
        prompt: "previous".into(),
        entries,
        model: "m".into(),
        attachments: vec![],
        context: String::new(),
        message_times: vec![],
    });
    history
}

#[test]
fn uncertain_or_ambiguous_results_and_exhausted_budgets_never_replay() {
    use super::continuation_prompt as continuation;
    for (name, id) in [
        ("terminal", None),
        ("terminal", Some("call")),
        ("read_file", Some("other")),
        ("delegate_task", Some("call")),
        ("plugin__write", Some("call")),
        ("read_file", None),
    ] {
        assert!(continuation(&step(name, id), 3).is_err());
    }
    let mut history = step("read_file", Some("call"));
    assert!(continuation(&history, 1).is_err());
    let (_, count, left) = continuation(&history, 2).unwrap();
    assert_eq!((count, left), (1, 1));
    history.turns[0].status = Status::Complete;
    assert!(continuation(&history, 3).is_err());
    history.turns[0].status = Status::Interrupted;
    history.turns[0].entries.clear();
    assert!(continuation(&history, 3).is_err());
}

#[test]
fn a_child_cannot_resume_a_sibling_or_recreate_a_missing_lock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let batch = "a".repeat(32);
    let id = format!("{batch}-0");
    let dir = root.join("subagents").join(&id);
    let other = root.join("subagents").join(format!("{batch}-1"));
    for path in [&dir, &other] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("session.lock"), "").unwrap();
    }
    let mut row = Progress {
        id,
        delegation_id: batch,
        task_index: 0,
        task_count: 2,
        session_dir: dir.clone(),
        ..Default::default()
    };
    check_child_directory(root, &row).unwrap();
    row.session_dir = other;
    assert!(check_child_directory(root, &row).is_err());
    row.session_dir = dir.clone();
    row.task_index = 1;
    assert!(check_child_directory(root, &row).is_err());
    row.task_index = 0;
    fs::remove_file(dir.join("session.lock")).unwrap();
    assert!(check_child_directory(root, &row).is_err());
    assert!(!dir.join("session.lock").exists());
}

#[test]
fn plain_assistant_text_does_not_spend_another_round_of_tool_budget() {
    let mut history = step("read_file", Some("call"));
    history.turns[0].entries.push(Entry::Assistant {
        text: "The read completed before the interruption.".into(),
        continuation: None,
        calls: Vec::new(),
    });
    let (_, calls, remaining) = continuation_prompt(&history, 3).unwrap();
    assert_eq!((calls, remaining), (1, 2));
}

#[tokio::test]
async fn progress_adds_current_calls_to_the_prior_count_without_double_counting_snapshots() {
    let (tx, snapshots) = async_channel::unbounded();
    let (updates, rx) = async_channel::unbounded();
    for result in [None, Some("call")] {
        tx.send(Event::Snapshot(step("read_file", result)))
            .await
            .unwrap();
    }
    drop(tx);
    forward_child_events(snapshots, Some(updates), Progress::default(), 3).await;
    for pending in [Some("read_file"), None] {
        let Event::Subagent(progress) = rx.try_recv().unwrap() else {
            panic!("expected progress")
        };
        assert_eq!(progress.tool_count, 4);
        assert_eq!(progress.current_tool.as_deref(), pending);
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_first_attempt_and_a_cancelled_sibling_keep_distinct_durable_outcomes() {
    let root = tempfile::tempdir().unwrap();
    let ledger = DelegationControls::open(root.path()).unwrap();
    let parent = CancellationToken::new();
    let mut rows = ["one", "two", "three"].map(|id| Progress {
        id: id.into(),
        delegation_id: if id == "one" { "left" } else { "right" }.into(),
        status: "queued".into(),
        background: true,
        ..Default::default()
    });
    let tokens = ledger.enqueue(&rows, &parent).unwrap();
    for (row, token) in rows.iter_mut().zip(&tokens) {
        assert!(ledger.start(row, 3, token).await.unwrap());
        ledger.bind(row, [7; 32]).unwrap();
        row.status = "completed".into();
        row.summary = Some(format!("output from {}", row.id));
    }
    assert_eq!(ledger.stop_automatic_resume().unwrap(), 0);
    assert_eq!(ledger.cancel(Some("missing")).unwrap(), 0);
    assert_eq!(ledger.cancel(Some("right")).unwrap(), 2);
    assert_eq!(ledger.cancel(Some("two")).unwrap(), 0);
    assert!(!tokens[0].is_cancelled());
    assert!(tokens[1].is_cancelled() && tokens[2].is_cancelled());
    for row in rows {
        ledger.finish(row).unwrap();
    }
    drop(ledger);
    let reopened = DelegationControls::open(root.path()).unwrap();
    assert_eq!(reopened.stop_automatic_resume().unwrap(), 0);
    for row in reopened.list(None) {
        let saved = outcome(&row);
        assert_eq!(saved["recovered"], false);
        assert_eq!(saved["resume_attempts"], 0);
        if row.id == "one" {
            assert_eq!(row.status, "completed");
            assert_eq!(saved["stopped"], false);
        } else {
            assert_eq!(row.status, "interrupted");
            assert_eq!(saved["stopped"], true);
            assert_eq!(
                saved["last_stopped_outcome"],
                format!("output from {}", row.id)
            );
        }
    }
}

#[tokio::test]
async fn a_cancelled_parent_fences_an_automatic_attempt_before_the_operator_can_stop_it() {
    let (_root, ledger, mut job) = interrupted();
    let parent = CancellationToken::new();
    let token = ledger.resume(&mut job, true, &parent).unwrap();
    assert!(ledger.start(&mut job, 1, &token).await.unwrap());
    parent.cancel();
    assert!(token.is_cancelled());
    job.status = "completed".into();
    job.summary = Some("late report".into());
    let settled = ledger.finish(job).unwrap();
    assert_eq!(settled.status, "interrupted");
    assert_eq!(outcome(&settled)["last_stopped_outcome"], "late report");
    assert_eq!(outcome(&settled)["recovered"], false);
    assert_eq!(ledger.stop_automatic_resume().unwrap(), 0);
}
