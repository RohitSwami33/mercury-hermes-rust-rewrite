use axum::{Json, Router, routing::post};
use mercury_engine::{Config, Entry, Session};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn terminal_tool(request: &Value) -> Option<&Value> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|tool| tool["function"]["name"] == "terminal")
}

#[tokio::test]
async fn terminal_tools_and_checkpoint_paths_follow_profile_settings() {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new().route(
        "/v1/chat/completions",
        post({
            let seen = seen.clone();
            move |Json(body): Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(body);
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = Config {
        base_url,
        model: "test-model".into(),
        api_key: String::new(),
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
    };

    for (index, (terminal_tools, checkpoints_enabled)) in
        [(false, false), (true, false), (true, true)].into_iter().enumerate()
    {
        let profile = tempdir().unwrap();
        let patch = json!({
            "terminal_tools": terminal_tools,
            "checkpoints_enabled": checkpoints_enabled,
        });
        mercury_engine::settings::ProfileSettings::update(profile.path(), patch.as_object().unwrap()).unwrap();
        let dir = profile.path().join(format!("chat-{index}"));
        let mut session = Session::open_for_profile(&dir, Some(profile.path()), profile.path()).unwrap();
        session.enable_local_processes(&format!("chat-{index}")).unwrap();
        let (events, _rx) = async_channel::unbounded();
        session.turn(config.clone(), "hello".into(), events, CancellationToken::new()).await.unwrap();
    }
    server.abort();

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(terminal_tool(&requests[0]).is_none(), "terminal_tools=false must omit terminal");
    let no_cp = terminal_tool(&requests[1]).expect("terminal_tools=true must include terminal");
    assert!(
        no_cp["function"]["parameters"]["properties"].get("checkpoint_paths").is_none(),
        "checkpoints_enabled=false must omit checkpoint_paths"
    );
    let with_cp = terminal_tool(&requests[2]).expect("terminal_tools=true must include terminal");
    assert_eq!(
        with_cp["function"]["parameters"]["properties"]["checkpoint_paths"]["minItems"],
        0,
        "checkpoints_enabled=true must allow an empty file selection"
    );
}

#[tokio::test]
async fn reopened_pre_upgrade_snapshot_and_checkpoint_toggle_keep_terminal_usable() {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let mode: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let app = Router::new().route(
        "/v1/chat/completions",
        post({
            let seen = seen.clone();
            let mode = mode.clone();
            move |Json(body): Json<Value>| {
                let seen = seen.clone();
                let mode = mode.clone();
                async move {
                    let last = body["messages"]
                        .as_array()
                        .and_then(|messages| messages.last())
                        .unwrap_or(&Value::Null);
                    let has_tool_result = last["role"] == "tool";
                    let retry = has_tool_result
                        && last["content"].as_str().is_some_and(|result| result.contains("pass []"));
                    let call_terminal = *mode.lock().unwrap() && (!has_tool_result || retry);
                    let paths = if last["content"] == "run pwd enabled" {
                        json!(["."])
                    } else {
                        json!([])
                    };
                    seen.lock().unwrap().push(body);
                    let payload = if call_terminal {
                        format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({
                                "choices": [{
                                    "index": 0,
                                    "delta": {
                                        "tool_calls": [{
                                            "index": 0,
                                            "id": if retry { "term-retry" } else { "term-1" },
                                            "type": "function",
                                            "function": {
                                                "name": "terminal",
                                                "arguments": json!({"command":"pwd","checkpoint_paths":paths}).to_string()
                                            }
                                        }]
                                    },
                                    "finish_reason": "tool_calls"
                                }]
                            })
                        )
                    } else {
                        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into()
                    };
                    ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], payload)
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = Config {
        base_url,
        model: "test-model".into(),
        api_key: String::new(),
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
    };

    let profile = tempdir().unwrap();
    let set_settings = |checkpoints_enabled: bool| {
        let patch = json!({
            "terminal_tools": true,
            "checkpoints_enabled": checkpoints_enabled,
            "approval_mode": "off",
        });
        mercury_engine::settings::ProfileSettings::update(profile.path(), patch.as_object().unwrap()).unwrap();
    };
    set_settings(true);
    let dir = profile.path().join("sessions/chat-upgrade");

    // Turn 1: pin a snapshot in the chat's SQLite database.
    {
        let mut session = Session::open_for_profile(&dir, Some(profile.path()), profile.path()).unwrap();
        session.enable_local_processes("chat-upgrade").unwrap();
        let (events, _rx) = async_channel::unbounded();
        session.turn(config.clone(), "pin snapshot".into(), events, CancellationToken::new()).await.unwrap();
    }

    // Rewrite the stored terminal tool to the pre-upgrade schema.
    let rewrite_to_legacy = || {
        let db = mercury_engine::db::open(profile.path()).unwrap();
        let mut stmt = db.prepare("SELECT conversation, scope, body FROM conversation_prompt_snapshots").unwrap();
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        drop(stmt);
        assert!(!rows.is_empty(), "expected a pinned prompt snapshot");
        for (conversation, scope, body) in rows {
            let mut value: Value = serde_json::from_str(&body).unwrap();
            for tool in value["tools"].as_array_mut().unwrap() {
                if tool["function"]["name"] == "terminal" {
                    let paths = &mut tool["function"]["parameters"]["properties"]["checkpoint_paths"];
                    paths["minItems"] = json!(1);
                    paths["description"] =
                        json!("With workspace checkpoints enabled, select workspace-relative UTF-8 files for a foreground command's rollback.");
                }
            }
            db.execute(
                "UPDATE conversation_prompt_snapshots SET body = ?1 WHERE conversation = ?2 AND scope = ?3",
                rusqlite::params![serde_json::to_string(&value).unwrap(), conversation, scope],
            ).unwrap();
        }
    };

    let last_terminal_result = |session: &Session| -> Value {
        let text = session.history().turns.last().unwrap().entries.iter().rev().find_map(|entry| match entry {
            Entry::Tool { name, result, .. } if name == "terminal" => Some(result.as_str()),
            _ => None,
        }).expect("terminal tool entry");
        serde_json::from_str(text).unwrap()
    };

    *mode.lock().unwrap() = true;

    // Case A: Reopen pre-upgrade snapshot with checkpoints_enabled=false; plain terminal call succeeds.
    rewrite_to_legacy();
    set_settings(false);
    let mut reopened = Session::open_for_profile(&dir, Some(profile.path()), profile.path()).unwrap();
    reopened.enable_local_processes("chat-upgrade").unwrap();
    let (events, _rx) = async_channel::unbounded();
    reopened.turn(config.clone(), "run pwd disabled".into(), events, CancellationToken::new()).await.unwrap();
    let res_a = last_terminal_result(&reopened);
    assert_eq!(res_a["exit_code"], 0, "pre-upgrade snapshot with checkpoints disabled must execute terminal: {res_a}");

    // Case B: Toggle checkpoints_enabled=true on the same existing chat without manual context refresh.
    set_settings(true);
    let (events, _rx) = async_channel::unbounded();
    reopened.turn(config.clone(), "run pwd toggled".into(), events, CancellationToken::new()).await.unwrap();
    let res_b = last_terminal_result(&reopened);
    assert_eq!(res_b["exit_code"], 0, "checkpoint toggle in existing chat must execute terminal: {res_b}");
    drop(reopened);

    // Case C: Reopen with checkpoints enabled and recover from a workspace-root selection.
    rewrite_to_legacy();
    let mut reopened_enabled = Session::open_for_profile(&dir, Some(profile.path()), profile.path()).unwrap();
    reopened_enabled.enable_local_processes("chat-upgrade").unwrap();
    reopened_enabled.allow_terminal_checkpoints("chat-upgrade");
    let (events, _rx) = async_channel::unbounded();
    reopened_enabled.turn(config, "run pwd enabled".into(), events, CancellationToken::new()).await.unwrap();
    assert!(reopened_enabled.history().turns.last().unwrap().entries.iter().any(|entry| {
        matches!(entry, Entry::Tool { name, approved: false, result, .. }
            if name == "terminal"
                && result.contains("Checkpoint must name a workspace file")
                && result.contains("pass []"))
    }));
    let res_c = last_terminal_result(&reopened_enabled);
    assert_eq!(res_c["exit_code"], 0, "pre-upgrade snapshot with checkpoints enabled must execute terminal: {res_c}");

    server.abort();

    let requests = seen.lock().unwrap();
    assert!(
        terminal_tool(&requests[1]).unwrap()["function"]["parameters"]["properties"]
            .get("checkpoint_paths")
            .is_none(),
        "Case A should refresh pinned terminal to omit checkpoint_paths"
    );
    assert!(
        terminal_tool(&requests[3]).unwrap()["function"]["parameters"]["properties"]
            .get("checkpoint_paths")
            .is_some(),
        "Case B should refresh pinned terminal to include checkpoint_paths after toggle"
    );
    assert_eq!(
        terminal_tool(&requests[5]).unwrap()["function"]["parameters"]["properties"]
            ["checkpoint_paths"]["minItems"],
        0,
        "Case C should refresh the pinned terminal schema to allow an empty selection"
    );
}
