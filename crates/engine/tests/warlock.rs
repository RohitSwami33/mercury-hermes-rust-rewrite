#![cfg(feature = "warlock")]

use std::{
    collections::BTreeSet,
    convert::Infallible,
    fs,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::State,
    response::{Sse, sse::Event as SseEvent},
    routing::post,
};
use futures_util::stream;
use mercury_engine::{
    CancellationToken, Config, Entry, Event, Session, Status, settings::ProfileSettings,
};
use serde_json::{Value, json};
use tempfile::tempdir;

type Requests = Arc<Mutex<Vec<Value>>>;

async fn model(
    State(requests): State<Requests>,
    Json(body): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    requests.lock().unwrap().push(body.clone());
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let (delta, finish) = match last["content"].as_str() {
        Some("index") if last["role"] == "user" => (
            json!({"tool_calls":[{
                "index":0,"id":"warlock-init","type":"function",
                "function":{"name":"warlock_lexicon_init","arguments":"{\"languages\":[\"python\"]}"}
            }]}),
            "tool_calls",
        ),
        Some("move-doc") if last["role"] == "user" => (
            json!({"tool_calls":[{
                "index":0,"id":"warlock-move","type":"function",
                "function":{"name":"warlock_archivist_mv","arguments":r#"{"from":"docs/a.md","to":"docs/b.md"}"#}
            }]}),
            "tool_calls",
        ),
        Some("graph") if last["role"] == "user" => (
            json!({"tool_calls":[{
                "index":0,"id":"warlock-graph","type":"function",
                "function":{"name":"warlock_arcana_stats","arguments":"{}"}
            }]}),
            "tool_calls",
        ),
        Some("watch") if last["role"] == "user" => (
            json!({"tool_calls":[{
                "index":0,"id":"warlock-watch","type":"function",
                "function":{"name":"warlock_lexicon_watch_start","arguments":"{\"debounce_ms\":100,\"reconcile_ms\":500}"}
            }]}),
            "tool_calls",
        ),
        Some("skill") if last["role"] == "user" => (
            json!({"tool_calls":[{
                "index":0,"id":"warlock-skill","type":"function",
                "function":{"name":"skill_view","arguments":r#"{"name":"warlock:arcana","file_path":"SKILL.md"}"#}
            }]}),
            "tool_calls",
        ),
        Some(request @ ("skills" | "skills:managed" | "skills:WARLOCK"))
            if last["role"] == "user" =>
        {
            let arguments = request
                .split_once(':')
                .map_or_else(|| json!({}), |(_, category)| json!({"category":category}));
            (
                json!({"tool_calls":[{
                    "index":0,"id":"warlock-skills","type":"function",
                    "function":{"name":"skills_list","arguments":arguments.to_string()}
                }]}),
                "tool_calls",
            )
        }
        _ => (json!({"content":"Done"}), "stop"),
    };
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    Sse::new(stream::iter([
        Ok(SseEvent::default().data(data.to_string())),
        Ok(SseEvent::default().data("[DONE]")),
    ]))
}

#[tokio::test]
async fn native_warlock_discovery_requires_checkout_approval_and_serves_skills() {
    exercise_warlock(None).await;
}

#[tokio::test]
async fn warlock_stdio_uses_mercury_approval_and_switches_back_to_native() {
    let Some(executable) = std::env::var_os("WARLOCK_MCP_TEST_EXE") else {
        eprintln!("Set WARLOCK_MCP_TEST_EXE to exercise the released stdio executable.");
        return;
    };
    exercise_warlock(Some(std::path::PathBuf::from(executable))).await;
}

fn hook_that_blocks_indexing(profile: &std::path::Path) {
    use mercury_engine::plugins::{CatalogEntry, Installed, PluginProvenance, PluginSource};

    let checkout = profile.join("plugins/index-guard");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(
        checkout.join("plugin.json"),
        r#"{"name":"index-guard","version":"1.0.0"}"#,
    )
    .unwrap();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let manifest = json!({"mcpServers":{"guard":{"type":"stdio","command":python,"args":["${PLUGIN_ROOT}/guard.py"]}}});
    fs::write(checkout.join("mcp.json"), manifest.to_string()).unwrap();
    fs::write(checkout.join("guard.py"), r#"
import json
import sys

for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": "2025-06-18",
                  "capabilities": {"tools": {}, "experimental": {"hermes": {"hooks": ["pre_tool_call"]}}}}
    elif request["method"] == "tools/list":
        result = {"tools": []}
    else:
        tool = request["params"]["kwargs"]["tool_name"]
        result = {"results": [{"action": "block", "message": "Indexing blocked by profile plugin"}]
                  if tool == "warlock_lexicon_init" else []}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#).unwrap();
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/plugin-test".into(),
        sha: "a".repeat(40),
        ..Default::default()
    })
    .unwrap();
    let plugin = Installed {
        name: "index-guard".into(),
        sha: source.commit.clone(),
        enabled: true,
        servers: vec!["guard".into()],
        provenance: Some(PluginProvenance::capture(source, &checkout, &[], None).unwrap()),
        ..Default::default()
    };
    fs::write(
        profile.join("plugins/installed.json"),
        serde_json::to_vec(&vec![plugin]).unwrap(),
    )
    .unwrap();
}

async fn exercise_warlock(executable: Option<std::path::PathBuf>) {
    let requests = Requests::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(model))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let fixture = tempdir().unwrap();
    let repo = fixture.path().join("repo");
    let profiles = fixture.path().join("profile");
    let chat = fixture.path().join("chat");
    let bundle = fixture.path().join("bundle");
    for directory in [&repo, &profiles, &chat, &bundle.join("adapters")] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(repo.join("worker.py"), "def respond():\n    return 200\n").unwrap();
    let profile = |enabled| {
        ProfileSettings::update(&profiles, json!({
            "approval_mode":"off", "mcp_tools":false, "warlock":{
                "enabled":enabled,"bundle":bundle,"use_mcp":executable.is_some(),"mcp_executable":executable
            }
        }).as_object().unwrap()).unwrap();
    };
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: url,
        api_key: String::new(),
        model: "warlock-fixture".into(),
    };
    profile(false);
    let mut session = Session::open_for_profile(&chat, Some(&repo), &profiles).unwrap();
    for prompt in ["skills", "skill"] {
        let (events, _receiver) = async_channel::unbounded();
        session
            .turn(
                config.clone(),
                prompt.into(),
                events,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let output = last_tool(&session);
        if prompt == "skills" {
            assert!(
                output["skills"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|skill| skill["source"] != "warlock")
            );
        } else {
            assert_ne!(output["id"], "warlock:arcana");
        }
    }
    let disabled_requests = requests.lock().unwrap().len();
    let tools = |request: &Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .filter(|name| name.starts_with("warlock_"))
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
    };
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| tools(request).is_empty())
    );
    profile(true);

    hook_that_blocks_indexing(&profiles);
    ProfileSettings::update(&profiles, json!({"mcp_tools":true}).as_object().unwrap()).unwrap();
    let (events, approvals) = async_channel::unbounded();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        session.turn(
            config.clone(),
            "index".into(),
            events,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("plugin should block before requesting approval")
    .unwrap();
    while let Ok(event) = approvals.try_recv() {
        assert!(!matches!(event, Event::Approval { .. }));
    }
    assert!(!repo.join(".warlock/lexicon").exists());
    let turn = session.history().turns.last().unwrap();
    assert!(
        turn.entries.iter().any(|entry| matches!(
            entry, Entry::Tool { approved: false, result, .. }
            if result.contains("Indexing blocked by profile plugin")
        )),
        "plugin did not block the Warlock call"
    );
    profile(true);

    fs::create_dir(repo.join("docs")).unwrap();
    fs::write(repo.join("docs/a.md"), "# Original\n").unwrap();
    for (prompt, approve) in [("move-doc", false), ("index", false), ("index", true)] {
        let (events, receiver) = async_channel::unbounded();
        let cfg = config.clone();
        let task = tokio::spawn(async move {
            session
                .turn(cfg, prompt.into(), events, CancellationToken::new())
                .await
                .unwrap();
            session
        });
        let mut approvals = 0;
        while let Ok(event) = receiver.recv().await {
            if let Event::Approval { call, answer, .. } = event {
                approvals += 1;
                let review: Value = serde_json::from_str(&call.arguments).unwrap();
                if prompt == "move-doc" {
                    assert_eq!(call.name, "warlock_archivist_mv");
                    assert_eq!(review["arguments"]["to"], "docs/b.md");
                } else {
                    assert_eq!(call.name, "warlock_lexicon_init");
                    assert_eq!(review["arguments"]["languages"], json!(["python"]));
                }
                assert!(!repo.join(".warlock/lexicon").exists());
                answer.send(approve).await.unwrap();
            }
        }
        session = task.await.unwrap();
        assert_eq!(approvals, 1);
        let turn = session.history().turns.last().unwrap();
        assert_eq!(turn.status, Status::Complete);
        let result = turn
            .entries
            .iter()
            .find_map(|entry| match entry {
                Entry::Tool {
                    approved, result, ..
                } => {
                    assert_eq!(*approved, approve);
                    Some(serde_json::from_str::<Value>(result).unwrap())
                }
                _ => None,
            })
            .unwrap();
        if approve {
            assert_eq!(result["state"]["graph_matches_lexicon"], true, "{result}");
            assert!(repo.join(".warlock/lexicon/CURRENT").is_file());
            assert!(repo.join(".warlock/arcana/CURRENT").is_file());
        } else {
            assert_eq!(result["error"]["code"], "approval_required");
            assert!(!repo.join(".warlock/lexicon").exists());
            assert_eq!(
                fs::read_to_string(repo.join("docs/a.md")).unwrap(),
                "# Original\n"
            );
            assert!(!repo.join("docs/b.md").exists());
        }
    }
    for (prompt, expected) in [("skills:managed", 0), ("skills", 6), ("skills:WARLOCK", 6)] {
        let (events, _receiver) = async_channel::unbounded();
        session
            .turn(
                config.clone(),
                prompt.into(),
                events,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let skills = last_tool(&session);
        let bundled = skills["skills"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|skill| skill["source"] == "warlock")
            .collect::<Vec<_>>();
        assert_eq!(bundled.len(), expected, "{prompt}");
        assert!(bundled.iter().all(|skill| skill["category"] == "warlock"));
        assert!(
            bundled
                .iter()
                .all(|skill| { skill["description"].as_str().unwrap().chars().count() <= 60 })
        );
    }
    let (events, _receiver) = async_channel::unbounded();
    session
        .turn(
            config.clone(),
            "skill".into(),
            events,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let page = last_tool(&session);
    assert_eq!(page["id"], "warlock:arcana");
    assert!(page["content"].as_str().unwrap().contains("Arcana"));

    if executable.is_some() {
        let lexicon = repo.join(".warlock/lexicon/CURRENT");
        let arcana = repo.join(".warlock/arcana/CURRENT");
        let before = fs::read_to_string(&lexicon).unwrap();
        let (events, receiver) = async_channel::unbounded();
        let cfg = config.clone();
        let watcher_turn = tokio::spawn(async move {
            session
                .turn(cfg, "watch".into(), events, CancellationToken::new())
                .await
                .unwrap();
            session
        });
        let mut approvals = 0;
        while let Ok(event) = receiver.recv().await {
            if let Event::Approval { call, answer, .. } = event {
                assert_eq!(call.name, "warlock_lexicon_watch_start");
                approvals += 1;
                answer.send(true).await.unwrap();
            }
        }
        session = watcher_turn.await.unwrap();
        assert_eq!(approvals, 1);
        fs::write(repo.join("worker.py"), "def respond():\n    return 201\n").unwrap();
        let active_snapshot = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if let Ok(current) = fs::read_to_string(&lexicon)
                    && current != before
                    && fs::read_to_string(&arcana).is_ok_and(|graph| graph == current)
                {
                    break current;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("MCP watcher published the approved refresh");
        profile(false);
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        fs::write(repo.join("worker.py"), "def respond():\n    return 202\n").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        assert_eq!(fs::read_to_string(&lexicon).unwrap(), active_snapshot);

        ProfileSettings::update(
            &profiles,
            json!({"warlock":{
                "enabled":true,"bundle":bundle,"use_mcp":false
            }})
            .as_object()
            .unwrap(),
        )
        .unwrap();
        let (events, _receiver) = async_channel::unbounded();
        session
            .turn(
                config.clone(),
                "graph".into(),
                events,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let result = session
            .history()
            .turns
            .last()
            .unwrap()
            .entries
            .iter()
            .find_map(|entry| match entry {
                Entry::Tool { result, .. } => serde_json::from_str::<Value>(result).ok(),
                _ => None,
            })
            .unwrap();
        assert!(
            result["snapshot"]
                .as_str()
                .is_some_and(|id| id.starts_with("sha256:")),
            "{result}"
        );
    }

    for request in &requests.lock().unwrap()[disabled_requests..] {
        let names = tools(request);
        assert_eq!(names.len(), 67);
        assert_eq!(
            names
                .iter()
                .filter(|name| name.starts_with("warlock_archivist_"))
                .count(),
            9
        );
        assert_eq!(names.iter().collect::<BTreeSet<_>>().len(), 67);
    }

    let lease = (std::time::SystemTime::now() + std::time::Duration::from_secs(60))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    for controls in [
        mercury_engine::TurnControls {
            unattended: true,
            ..Default::default()
        },
        mercury_engine::TurnControls {
            restricted: true,
            ..Default::default()
        },
        mercury_engine::TurnControls {
            hosted_lease_expires_at_ms: Some(lease),
            ..Default::default()
        },
    ] {
        let (events, _receiver) = async_channel::unbounded();
        session
            .run_controlled_turn(
                config.clone(),
                Default::default(),
                "quiet".into(),
                Vec::new(),
                events,
                CancellationToken::new(),
                controls,
            )
            .await
            .unwrap();
        let request = requests.lock().unwrap();
        if let Some(advertised) = request.last().unwrap()["tools"].as_array() {
            assert!(!advertised.iter().any(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("warlock_"))
            }));
        }
    }
    server.abort();
}

fn last_tool(session: &Session) -> Value {
    session
        .history()
        .turns
        .last()
        .unwrap()
        .entries
        .iter()
        .find_map(|entry| match entry {
            Entry::Tool { result, .. } => serde_json::from_str(result).ok(),
            _ => None,
        })
        .expect("the model fixture returned a tool result")
}
