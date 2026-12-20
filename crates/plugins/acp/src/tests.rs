use super::*;
use crate::mcp;
use std::cell::RefCell;

#[derive(Default)]
struct OwnerLog {
    seen: RefCell<Vec<(String, Value)>>,
    changed: RefCell<Value>,
}

impl Owner for &OwnerLog {
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.seen.borrow_mut().push((method.to_owned(), params));
        Ok(match method {
            "gateway.capabilities" => json!({"client_mcp":true}),
            "runtime.describe" => json!({"instance_id":"instance"}),
            "projects.for_cwd" => json!({"project":{"id":"work"}}),
            "session.create" => json!({"session_id":"native-1"}),
            "session.resume" => {
                let mut frame = json!({
                    "session_id":"native-1","running":false,"execution_generation":3,"revision":5,
                    "info":{"cwd":self.seen.borrow().iter().find(|(method,_)|method=="session.cwd.set").unwrap().1["cwd"]},
                    "messages":[
                        {"role":"user","text":"yesterday"},
                        {"role":"assistant","text":"opening","tool_calls":[{"id":"c","function":{"name":"read_file","arguments":"{}"}}]},
                        {"role":"tool","approved":true,"tool_call_id":"c","text":"file"},
                        {"role":"assistant","text":"finished"}
                    ]
                });
                if let Some(fields) = self.changed.borrow().as_object() {
                    frame.as_object_mut().unwrap().extend(fields.clone());
                }
                frame
            }
            "prompt.submit" => json!({"admission_id":"turn"}),
            "session.cwd.set" | "prompt.cancel" | "approval.respond" => json!({}),
            _ => panic!("unexpected call {method}"),
        })
    }
}

fn request(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":9,"method":method,"params":params})
}

#[derive(Default)]
struct RecoveringOwner {
    log: OwnerLog,
    fail: RefCell<Option<&'static str>>,
    sessions: RefCell<std::collections::BTreeMap<String, String>>,
}

#[tokio::test]
async fn consecutive_new_sessions_for_one_workspace_have_distinct_native_chats() -> Result<()> {
    let root = tempfile::tempdir()?;
    let owner = RecoveringOwner::default();
    let mut editor = Editor::new(&owner, root.path(), false).await?;
    editor.receive(request("initialize", json!({"protocolVersion":1}))).await?;
    let new = request("session/new", json!({"cwd":root.path(),"mcpServers":[]}));
    let first = editor.receive(new.clone()).await?;
    let second = editor.receive(new).await?;
    let first = first[0]["result"]["sessionId"].as_str().unwrap();
    let second = second[0]["result"]["sessionId"].as_str().unwrap();
    assert_ne!(first, second);
    assert_eq!(owner.sessions.borrow().len(), 2);
    Ok(())
}

impl Owner for &RecoveringOwner {
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let fail = self.fail.borrow().as_deref() == Some(method);
        if fail {
            self.fail.replace(None);
            anyhow::bail!("injected setup failure");
        }
        if method == "session.create" {
            self.log.seen.borrow_mut().push((method.into(), params.clone()));
            let mut sessions = self.sessions.borrow_mut();
            let next = format!("native-{}", sessions.len() + 1);
            let native = sessions.entry(params["request_id"].as_str().unwrap().into()).or_insert(next);
            return Ok(json!({"session_id":native}));
        }
        let mut response = (&self.log).call(method, params.clone()).await?;
        if method == "session.resume" {
            response["session_id"] = params["session_id"].clone();
        }
        Ok(response)
    }
}

#[tokio::test]
async fn retrying_either_setup_step_reuses_one_native_chat_and_load_failures_keep_it() -> Result<()> {
    for failure in ["session.cwd.set", "session.resume"] {
        let root = tempfile::tempdir()?;
        let owner = RecoveringOwner::default();
        owner.fail.replace(Some(failure));
        let mut editor = Editor::new(&owner, root.path(), false).await?;
        editor.receive(request("initialize", json!({"protocolVersion":1}))).await?;
        let new = request("session/new", json!({"cwd":root.path(),"mcpServers":[]}));
        let failed = editor.receive(new.clone()).await?;
        assert_eq!(failed[0]["error"]["code"], -32602, "{failure}");
        assert_eq!(owner.sessions.borrow().len(), 1);
        let created = editor.receive(new.clone()).await?;
        let session = created[0]["result"]["sessionId"].as_str().unwrap();
        assert!(session.starts_with("native-1."));
        assert_eq!(owner.sessions.borrow().len(), 1, "retry finishes the first chat");
        let load = request("session/load", json!({"cwd":root.path(),"sessionId":session,"mcpServers":[]}));
        owner.fail.replace(Some("session.resume"));
        assert_eq!(editor.receive(load.clone()).await?[0]["error"]["code"], -32602);
        let loaded = editor.receive(load).await?;
        assert_eq!(loaded.last().unwrap()["result"], json!({}));
        assert_eq!(owner.sessions.borrow().len(), 1, "a resumed chat survives failed setup");
        let next = editor.receive(new).await?;
        assert!(next[0]["result"]["sessionId"].as_str().unwrap().starts_with("native-2."));
        assert_eq!(owner.sessions.borrow().len(), 2, "successful setup releases the creation identity");
    }
    Ok(())
}

fn event(kind: &str, payload: Value) -> Value {
    json!({"type":kind,"session_id":"native-1","admission_id":"turn","payload":payload})
}

fn prompt(session: &Value) -> Value {
    request(
        "session/prompt",
        json!({"sessionId":session,"prompt":[{"type":"text","text":"Write"},{"type":"text","text":"this"}]}),
    )
}

async fn init(editor: &mut Editor<&OwnerLog>) {
    let init = request("initialize", json!({"protocolVersion":1}));
    let response = editor.receive(init).await.unwrap();
    assert_eq!(response[0]["result"]["protocolVersion"], 1);
    assert_eq!(
        response[0]["result"]["agentCapabilities"]["loadSession"],
        true
    );
}

async fn fresh(editor: &mut Editor<&OwnerLog>, cwd: &Path) -> Value {
    init(editor).await;
    let created = editor
        .receive(request("session/new", json!({"cwd":cwd,"mcpServers":[]})))
        .await
        .unwrap();
    let session = created[0]["result"]["sessionId"].clone();
    assert!(session.as_str().unwrap().starts_with("native-1."));
    session
}

#[tokio::test]
async fn initialization_requires_valid_frames_and_an_existing_owner() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert!(
        Editor::new(&GatewayClient::default(), root.path(), false)
            .await
            .is_err()
    );
    let owner = OwnerLog::default();
    let mut editor = Editor::new(&owner, root.path(), false).await?;
    for (frame, code) in [
        (json!({"id":0}), -32600),
        (
            json!({"id":false,"method":"initialize","jsonrpc":"2.0"}),
            -32600,
        ),
        (request("session/new", json!({})), -32002),
        (request("initialize", json!({})), -32602),
    ] {
        assert_eq!(editor.receive(frame).await?[0]["error"]["code"], code);
    }
    init(&mut editor).await;
    let again = request("initialize", json!({"protocolVersion":1}));
    assert_eq!(editor.receive(again).await?[0]["error"]["code"], -32602);
    assert_eq!(
        editor.receive(request("other", json!({}))).await?[0]["error"]["code"],
        -32601
    );
    assert_eq!(
        editor
            .receive(request("session/new", json!({"cwd":"."})))
            .await?[0]["error"]["code"],
        -32602
    );
    Ok(())
}

#[tokio::test]
async fn reopening_verifies_the_project_and_restores_the_ordered_native_transcript() -> Result<()> {
    let root = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let log = OwnerLog::default();
    let mut first = Editor::new(&log, root.path(), false).await?;
    let session = fresh(&mut first, root.path()).await;
    let open = |cwd: &Path, session: &Value| {
        request(
            "session/load",
            json!({"cwd":cwd,"sessionId":session,"mcpServers":[]}),
        )
    };
    let create = log
        .seen
        .borrow()
        .iter()
        .find(|(m, _)| m == "session.create")
        .unwrap()
        .1
        .clone();
    assert_eq!(create["project_id"], "work");
    assert_eq!(create["source"], "acp");
    drop(first);
    let mut other_profile = Editor::new(&log, other.path(), false).await?;
    init(&mut other_profile).await;
    let mut second = Editor::new(&log, root.path(), false).await?;
    init(&mut second).await;
    let calls = log.seen.borrow().len();
    for result in [
        other_profile.receive(open(root.path(), &session)).await?,
        second.receive(open(other.path(), &session)).await?,
        second
            .receive(open(root.path(), &json!("arbitrary")))
            .await?,
        second
            .receive(open(root.path(), &json!("other.00")))
            .await?,
        second.receive(prompt(&session)).await?,
    ] {
        assert_eq!(result[0]["error"]["code"], -32602);
    }
    assert_eq!(log.seen.borrow().len(), calls);
    let replay = second.receive(open(root.path(), &session)).await?;
    assert_eq!(replay.len(), 6);
    assert_eq!(
        replay[0]["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(
        replay[0]["params"]["update"]["content"]["text"],
        "yesterday"
    );
    assert_eq!(replay[1]["params"]["update"]["content"]["text"], "opening");
    assert_eq!(replay[2]["params"]["update"]["kind"], "read");
    assert_eq!(replay[3]["params"]["update"]["rawOutput"], "file");
    assert_eq!(replay[3]["params"]["update"]["status"], "completed");
    assert_eq!(replay[4]["params"]["update"]["content"]["text"], "finished");
    assert_eq!(replay[5], wire::reply(&json!(9), json!({})));
    for changed in [
        json!({"running":true}),
        json!({"session_id":"other"}),
        json!({"info":{"cwd":other.path()}}),
    ] {
        log.changed.replace(changed);
        assert_eq!(
            second.receive(prompt(&session)).await?[0]["error"]["code"],
            -32602
        );
    }
    assert!(!log.seen.borrow().iter().any(|(m, _)| m == "prompt.submit"));
    Ok(())
}

fn permission(id: &str) -> Value {
    event(
        "approval.request",
        json!({"prompt_id":id,"command":"write_file","tool_id":"a","execution_generation":4,"choices":["once","deny"]}),
    )
}

#[tokio::test]
async fn a_stale_approval_response_keeps_the_editor_connection_and_other_frames_alive() -> Result<()> {
    let root = tempfile::tempdir()?;
    let owner = RecoveringOwner::default();
    let mut editor = Editor::new(&owner, root.path(), false).await?;
    editor.receive(request("initialize", json!({"protocolVersion":1}))).await?;
    let opened = editor.receive(request("session/new", json!({"cwd":root.path(),"mcpServers":[]}))).await?;
    let session = opened[0]["result"]["sessionId"].clone();
    assert!(editor.receive(prompt(&session)).await?.is_empty());
    assert_eq!(editor.event(&permission("stale"))?[0]["method"], "session/request_permission");
    owner.fail.replace(Some("approval.respond"));
    assert!(editor.receive(decide("stale", "once")).await?.is_empty());
    assert!(editor.receive(decide("stale", "once")).await?.is_empty());
    let following = editor.receive(request("initialize", json!({"protocolVersion":1}))).await?;
    assert_eq!(following[0]["error"]["code"], -32602, "the next frame is handled normally");
    assert_eq!(editor.event(&permission("following"))?[0]["method"], "session/request_permission");
    Ok(())
}

fn decide(id: &str, choice: &str) -> Value {
    wire::reply(
        &json!(id),
        json!({"outcome":{"outcome":"selected","optionId":choice}}),
    )
}

#[tokio::test]
async fn one_generation_owns_edits_and_cancel_retires_all_its_pending_decisions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let log = OwnerLog::default();
    let mut editor = Editor::new(&log, root.path(), false).await?;
    let session = fresh(&mut editor, root.path()).await;
    for invalid in [
        json!([]),
        json!([{"type":"image","text":"x"}]),
        json!([{"type":"text","text":" "}]),
    ] {
        let mut message = prompt(&session);
        message["params"]["prompt"] = invalid;
        assert_eq!(editor.receive(message).await?[0]["error"]["code"], -32602);
    }
    assert!(editor.receive(prompt(&session)).await?.is_empty());
    assert_eq!(
        editor.receive(prompt(&session)).await?[0]["error"]["code"],
        -32602
    );
    let submitted = log.seen.borrow().last().unwrap().1.clone();
    assert_eq!(submitted["text"], "Write\nthis");
    assert_eq!(submitted["expected_instance_id"], "instance");
    assert_eq!(submitted["expected_revision"], 5);
    assert_eq!(submitted["expected_generation"], 3);
    assert_eq!(submitted["client_mcp"], json!([]));
    for (key, value) in [("session_id", "other"), ("admission_id", "other")] {
        let mut wrong = permission("wrong");
        wrong[key] = json!(value);
        assert!(editor.event(&wrong)?.is_empty());
    }
    let started = editor.event(&event(
        "tool.start",
        json!({"tool_id":"a","name":"write_file","args":{"path":"note"}}),
    ))?;
    assert_eq!(started[0]["params"]["update"]["kind"], "edit");
    for (id, option) in [
        ("r1", "once"),
        ("r2", "deny"),
        ("r3", "allow_always"),
        ("r4", "once"),
        ("r5", "once"),
    ] {
        let ask = editor.event(&permission(id))?;
        assert_eq!(ask[0]["method"], "session/request_permission");
        assert_eq!(ask[0]["params"]["toolCall"]["toolCallId"], "a");
        assert!(editor.event(&permission(id))?.is_empty());
        let mut answer = decide(id, option);
        if id == "r4" {
            answer["error"] = json!({"code":-1});
        }
        if id == "r5" {
            answer["result"]["outcome"]["outcome"] = json!("cancelled");
        }
        editor.receive(answer).await?;
        editor.receive(decide(id, "once")).await?;
    }
    let done = editor.event(&event(
        "tool.complete",
        json!({"tool_id":"a","approved":false,"result":{}}),
    ))?;
    assert_eq!(done[0]["params"]["update"]["status"], "failed");
    editor.event(&permission("gone"))?;
    editor.event(&event("approval.settled", json!({"request_id":"gone"})))?;
    editor.receive(decide("gone", "once")).await?;
    editor.event(&permission("retired"))?;
    editor.event(&event("approval.cancelled", json!({})))?;
    editor.receive(decide("retired", "once")).await?;
    editor.event(&permission("later"))?;
    for _ in 0..2 {
        editor
            .receive(
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
            )
            .await?;
    }
    editor.receive(decide("later", "once")).await?;
    assert!(editor.event(&permission("after"))?.is_empty());
    let complete = editor.event(&event("message.complete", json!({"status":"complete"})))?;
    assert_eq!(complete[0]["result"]["stopReason"], "cancelled");
    let calls = log.seen.borrow();
    let decisions: Vec<_> = calls
        .iter()
        .filter(|(m, _)| m == "approval.respond")
        .map(|(_, p)| p)
        .collect();
    assert_eq!(decisions.len(), 5);
    assert_eq!(
        *decisions[0],
        json!({"session_id":"native-1","execution_generation":4,"prompt_id":"r1","choice":"once"})
    );
    assert!(decisions[1..].iter().all(|p| p["choice"] == "deny"));
    assert_eq!(
        calls.iter().filter(|(m, _)| m == "prompt.cancel").count(),
        1
    );
    assert_eq!(calls.last().unwrap().1["admission_id"], "turn");
    Ok(())
}

#[tokio::test]
async fn streamed_text_is_delivered_once_and_only_to_the_active_request() -> Result<()> {
    let root = tempfile::tempdir()?;
    let log = OwnerLog::default();
    let mut editor = Editor::new(&log, root.path(), false).await?;
    let session = fresh(&mut editor, root.path()).await;
    assert!(editor.event(&json!({"type":"gateway.ready"}))?.is_empty());
    assert!(editor.event(&event("message.start", json!({})))?.is_empty());
    assert!(editor.event(&json!({"type":"session.replay_gap"})).is_err());
    for (status, reason) in [
        ("complete", "end_turn"),
        ("interrupted", "cancelled"),
        ("error", ""),
    ] {
        assert!(editor.receive(prompt(&session)).await?.is_empty());
        let load = request(
            "session/load",
            json!({"sessionId":session,"cwd":root.path()}),
        );
        assert_eq!(editor.receive(load).await?[0]["error"]["code"], -32602);
        assert!(editor.event(&event("message.start", json!({})))?.is_empty());
        let update = editor.event(&event("message.delta", json!({"text":"你好"})))?;
        assert_eq!(update[0]["params"]["sessionId"], session);
        assert_eq!(update[0]["params"]["update"]["content"]["text"], "你好");
        let done = editor.event(&event(
            "message.complete",
            json!({"status":status,"text":"你好"}),
        ))?;
        assert_eq!(done.len(), 1);
        if reason.is_empty() {
            assert_eq!(done[0]["error"]["code"], -32603);
        } else {
            assert_eq!(done[0]["result"]["stopReason"], reason);
        }
    }
    editor.receive(prompt(&session)).await?;
    let fallback = editor.event(&event(
        "message.complete",
        json!({"status":"complete","text":"final"}),
    ))?;
    assert_eq!(fallback.len(), 2);
    assert_eq!(fallback[0]["params"]["update"]["content"]["text"], "final");
    editor.receive(prompt(&session)).await?;
    let empty = editor.event(&event(
        "message.complete",
        json!({"status":"complete","text":""}),
    ))?;
    assert_eq!(
        empty,
        [wire::reply(&json!(9), json!({"stopReason":"end_turn"}))]
    );
    for (name, kind) in [
        ("search_files", "search"),
        ("terminal", "execute"),
        ("client_docs__read", "other"),
    ] {
        assert_eq!(
            updates::started("s", "a", name, json!({}))["params"]["update"]["kind"],
            kind
        );
    }
    for result in [json!({"isError":true}), json!({"error":"no"})] {
        assert_eq!(
            updates::finished("s", "id", result, true)["params"]["update"]["status"],
            "failed"
        );
    }
    Ok(())
}

#[tokio::test]
async fn cli_options_are_local_explicit_and_stdio_parsing_is_bounded() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().to_str().unwrap();
    let parse = |args: Vec<&str>| options(args.into_iter().map(str::to_owned));
    for args in [
        vec![],
        vec!["--data-dir"],
        vec!["--data-dir", dir, "--data-dir", dir],
        vec!["--data-dir", dir, "--url"],
        vec!["--data-dir", dir, "--allow-mcp-stdio", "--allow-mcp-stdio"],
    ] {
        assert!(parse(args).is_err());
    }
    assert!(parse(vec!["--help"])?.is_none());
    let normal = parse(vec!["--data-dir", dir])?.unwrap();
    assert!(!normal.allow_mcp);
    assert_eq!(normal.root, root.path().canonicalize()?);
    assert!(
        parse(vec!["--allow-mcp-stdio", "--data-dir", dir])?
            .unwrap()
            .allow_mcp
    );
    let stop = serve(
        ["--data-dir".into(), dir.into()].into_iter(),
        async |_, _| anyhow::bail!("test offline"),
    )
    .await;
    assert!(stop.is_err());
    let mut exact = vec![b'x'; 2 * 1024 * 1024];
    assert_eq!(wire::read(&mut &exact[..]).await?.unwrap(), exact);
    exact.push(b'x');
    assert!(wire::read(&mut &exact[..]).await.is_err());
    let lines = format!(
        "bad\n{}\n",
        request("initialize", json!({"protocolVersion":1}))
    )
    .into_bytes();
    let log = OwnerLog::default();
    let mut editor = Editor::new(&log, root.path(), false).await?;
    let mut output = Vec::new();
    let (_tx, rx) = tokio::sync::broadcast::channel(2);
    run(
        &mut editor,
        wire::reader(std::io::Cursor::new(lines)),
        rx,
        &mut output,
    )
    .await?;
    let frames: Vec<Value> = String::from_utf8(output)?
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["error"]["code"], -32700);
    assert_eq!(frames[1]["id"], 9);
    assert_eq!(frames[1]["result"]["agentInfo"]["name"], "mercury");
    Ok(())
}

#[tokio::test]
async fn server_configuration_is_bound_without_persisting_the_environment() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cmd = std::env::current_exe()?;
    let server = |name: &str| json!({"name":name,"command":cmd,"env":[{"name":"FIXTURE","value":"private"}]});
    let parse = |s: Value| mcp::parse(&json!({"mcpServers":s}), true);
    let raw = server("docs-1");
    assert!(mcp::parse(&json!({"mcpServers":[raw]}), false).is_err());
    assert!(parse(json!([raw, raw])).is_err());
    for change in [
        json!({"type":"http"}),
        json!({"command":"relative"}),
        json!({"name":"_"}),
        json!({"name":"a/b"}),
        json!({"name":"abcdefghijklmnopqrstu"}),
        json!({"env":[{"name":"a=b","value":"x"}]}),
        json!({"env":[{"name":"","value":"x"}]}),
    ] {
        let mut invalid = raw.clone();
        invalid
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        assert!(parse(json!([invalid])).is_err());
    }
    let many = |n| {
        json!(
            (0..n)
                .map(|n| server(&format!("server{n}")))
                .collect::<Vec<_>>()
        )
    };
    assert_eq!(parse(many(8))?.len(), 8);
    assert!(parse(many(9)).is_err());
    let servers = parse(json!([raw]))?;
    let identity = identity::Identity::open(root.path())?;
    let session = identity.issue("native", root.path(), &servers)?;
    let descriptors = mcp::descriptors(&servers, &session)?;
    assert_eq!(descriptors[0]["name"], "docs-1");
    assert!(!session.ends_with(descriptors[0]["fingerprint"].as_str().unwrap()));
    assert_eq!(descriptors[0]["fingerprint"].as_str().unwrap().len(), 64);
    assert!(!json!(descriptors).to_string().contains("private"));
    assert!(identity.verify(&session, root.path(), &[]).is_err());
    let mut changed = raw.clone();
    changed["env"][0]["value"] = json!("different");
    assert!(
        identity
            .verify(&session, root.path(), &parse(json!([changed]))?)
            .is_err()
    );
    let mut missing = raw;
    missing["command"] = json!(root.path().join("missing"));
    assert!(parse(json!([missing])).is_err());
    std::fs::write(root.path().join(".acp-session-key"), "invalid")?;
    assert!(identity::Identity::open(root.path()).is_err());
    Ok(())
}
