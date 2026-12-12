use super::*;
use axum::{http::header, response::IntoResponse};
use mercury_engine::{CancellationToken, Entry, Session, Status};
use reliquary_memory::{Gateway, HostCredentialBinding, OwnerGrant, TrustedHostAdmission};
use std::sync::Mutex;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable Core memory-context owner pair"]
async fn native_context_packages_followups_and_drops_an_unsafe_projection() {
    let fixture = PathBuf::from(std::env::var_os("MERCURY_MEMORY_CONTEXT_FIXTURE").unwrap());
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let wire = requests.clone();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    const KEY: &str = "synthetic-context-provider-key";
    const ANSWER: &str = "Set the flag on each outgoing packet.";
    const EVIDENCE: &str = "Quasar sets the packet bit for outgoing updates.";
    let server = tokio::spawn(async move {
        let chat = move |Json(request): Json<Value>| {
            let wire = wire.clone();
            async move {
                if let Some(schema) = request
                    .pointer("/response_format/json_schema/name")
                    .and_then(Value::as_str)
                {
                    let input = request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|row| row["content"].as_str())
                        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                        .last()
                        .unwrap();
                    let response = if schema == "decision_response" {
                        assert_eq!(request["model"], "fixture");
                        json!({"version":1,"approved":input["state"]["candidates"].as_array().unwrap()
                            .iter().map(|row| row["memory"].clone()).collect::<Vec<_>>()})
                    } else {
                        assert_eq!(request["model"], "fixture-context");
                        let refs = input["lookups"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|step| step["evidence"].as_array())
                            .flatten()
                            .filter(|row| {
                                row["kind"] == "memory" && row["data"]["content"] == EVIDENCE
                            })
                            .map(|row| row["reference"].clone())
                            .collect::<Vec<_>>();
                        if schema == "memory_context_step" {
                            json!({"action": if refs.is_empty() {"search_memories"} else {"declare"},
                                "query":if refs.is_empty() {json!("quasar")} else {Value::Null},
                                "reference":null,"time_basis":null,"memories":refs})
                        } else {
                            let text = if input["question"] == "drop unsafe evidence" {
                                KEY
                            } else {
                                ANSWER
                            };
                            json!({"claims":[{"text":text,"references":refs.get(..1).unwrap()}],
                                "gaps":[],"follow_up":[]})
                        }
                    };
                    return Json(json!({"choices":[{"index":0,"message":{"role":"assistant",
                        "content":response.to_string()},"finish_reason":"stop"}]}))
                    .into_response();
                }
                let next = |name: &str, args: Value, id: &str| {
                    (
                        json!({"tool_calls":[{"index":0,"id":id,"type":"function",
                        "function":{"name":name,"arguments":args.to_string()}}]}),
                        "tool_calls",
                    )
                };
                let mut captures = wire.lock().unwrap();
                let latest = request["messages"].as_array().unwrap().last().unwrap();
                let (delta, finish) = match latest["role"].as_str() {
                    Some("user") => next(
                        "memory_context_retrieval",
                        json!({"question":
                        if latest["content"].as_str().unwrap().contains("omit") {
                            "drop unsafe evidence"
                        } else {
                            "show the quasar flag"
                        }}),
                        "context-1",
                    ),
                    Some("tool") => {
                        let result: Value =
                            serde_json::from_str(latest["content"].as_str().unwrap()).unwrap();
                        if let Some(reference) = result.pointer("/claims/0/references/0") {
                            next("memory_read", json!({"reference":reference}), "context-2")
                        } else {
                            (json!({"content":"Fixture completed."}), "stop")
                        }
                    }
                    _ => (json!({"content":"Fixture completed."}), "stop"),
                };
                captures.push(request);
                let row = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {row}\n\ndata: [DONE]\n\n"),
                )
                    .into_response()
            }
        };
        let embeddings = |Json(request): Json<Value>| async move {
            let data = request["input"].as_array().unwrap().iter().enumerate()
                .map(|(index, _)| json!({"index":index,"embedding":[1.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0]}))
                .collect::<Vec<_>>();
            Json(json!({"model":request["model"],"data":data}))
        };
        axum::serve(
            listener,
            Router::new()
                .route("/v1/chat/completions", post(chat))
                .route("/v1/embeddings", post(embeddings)),
        )
        .await
        .unwrap();
    });
    let profile = tempfile::tempdir().unwrap();
    let home = profile.path();
    let directory = home.join("reliquary");
    fs::create_dir(&directory).unwrap();
    let rel_file = directory.join("fixture.rel");
    let phy_file = directory.join("fixture.phy");
    fs::copy(fixture.join("fixture.rel"), &rel_file).unwrap();
    fs::copy(fixture.join("fixture.phy"), &phy_file).unwrap();
    let rel = Rel::open(rel_file).unwrap();
    let phy = Phylactery::open(phy_file).unwrap();
    let project = Rel::create(directory.join("Quasar project.rel")).unwrap();
    const PROJECT_EVIDENCE: &str = "The Quasar packet has a check in a separate REL.";
    {
        let gateway = Gateway::new();
        let owner = gateway.mount_rel(&project, true).unwrap();
        let token = "synthetic-context-project-editor-token";
        let (adapter, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
            "editor",
            token,
            [OwnerGrant::ManageRel(owner)],
        )])
        .install(&gateway)
        .unwrap();
        adapter
            .authenticate(token)
            .unwrap()
            .workspace_management(owner)
            .unwrap()
            .create_memory(
                "Quasar packet project".into(),
                PROJECT_EVIDENCE.into(),
                "fact".into(),
                "note".into(),
                1,
            )
            .unwrap();
    }
    save_state(
        &directory.join("topology-v1.json"),
        &json!({
            "version":2,"profile_id":"default","principal_id":"context-fixture",
            "main_rel":rel.owner_id(),"active_phy":phy.owner_id(),
            "projects":{"quasar-project":{"rel_id":project.owner_id()}},
            "owners":{
                rel.owner_id().to_string():{"kind":"rel","path":rel.path()},
                phy.owner_id().to_string():{"kind":"phylactery","path":phy.path()},
                project.owner_id().to_string():{"kind":"rel","path":project.path()},
            }
        }),
        false,
    )
    .unwrap();
    save_state(
        &directory.join("capture-enrollment-v1.json"),
        &json!({"version":1,"cutoff":1}),
        false,
    )
    .unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{address}/v1"),
        model: "fixture".into(),
        api_key: KEY.into(),
    };
    let embedding = EndpointStore::open(&home.join("providers"))
        .unwrap()
        .save(Some("embedding"), "Fixture embedding", &config)
        .unwrap();
    save_state(
        &home.join("agent-settings.json"),
        &json!({
            "memory_embedding":{"endpoint_id":embedding.id,"dimensions":8},
            "approval_mode":"off","mcp_tools":false,
        }),
        false,
    )
    .unwrap();
    crate::switchboard::save_switchboard_config(
        home,
        &[(
            reliquary_memory::ModelSlot::MemoryContext,
            Some(reliquary_memory::HostedModelRoute {
                endpoint: "chat".into(),
                model: Some("fixture-context".into()),
                reasoning_effort: None,
                embedding: None,
            }),
        )],
    )
    .unwrap();
    let home_for_mount = home.to_path_buf();
    let memory = tokio::task::spawn_blocking(move || {
        Arc::new(legacy(&home_for_mount, "default").unwrap().unwrap())
    })
    .await
    .unwrap();
    let library = Library::open(home.join("library")).unwrap();
    let chat = library
        .create_session(None, Some("Context fixture"))
        .unwrap();
    let binding = memory.binding_for_new_session(&chat).unwrap().unwrap();
    let sources = Arc::new(NativeChat {
        id: chat.id.clone(),
        binding: binding.clone(),
    });
    let backend = |admission: &str| {
        memory.clone().query(
            sources.clone(),
            binding.clone(),
            MemoryTurn {
                session_id: chat.id.clone(),
                admission_id: admission.into(),
                admitted_ns: 1,
                calendar_zone: "UTC".into(),
            },
        )
    };
    let chat_path = home.join("conversation");
    fs::create_dir(&chat_path).unwrap();
    let mut session = Session::open_for_profile(&chat_path, None, home).unwrap();
    let (events, _receiver) = async_channel::unbounded();
    for (turn, prompt) in [
        ("main", "Which outgoing Quasar packet flag is set?"),
        ("drop", "Please omit the unsafe Quasar output."),
    ] {
        session.set_native_memory(true, Some(backend(turn)));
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

    let calls = requests.lock().unwrap();
    let names = |index: usize| {
        calls[index]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect::<BTreeSet<_>>()
    };
    let exact = [
        "archive_read",
        "echo_read",
        "memory_read",
        "memory_traverse",
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    assert_eq!(calls.len(), 5);
    assert!(names(0).contains("memory_context_retrieval"));
    assert!(!names(0).contains("memory_query") && exact.is_disjoint(&names(0)));
    assert!(
        calls[0]["messages"]
            .to_string()
            .contains("Information relevant to this prompt may be available in memory.")
    );
    let first_prompt = calls[0]["messages"].to_string();
    assert!(first_prompt.contains("The matching RELs are "));
    assert!(first_prompt.contains("fixture.rel") && first_prompt.contains("Quasar project.rel"));
    assert!(!first_prompt.contains(PROJECT_EVIDENCE));
    assert!(!calls[0]["messages"].to_string().contains(EVIDENCE));
    assert!(exact.is_subset(&names(1)) && calls[1]["messages"].to_string().contains(ANSWER));
    assert!(calls[2]["messages"].to_string().contains(EVIDENCE));
    assert!(names(3).contains("memory_context_retrieval") && !names(3).contains("memory_query"));
    assert!(exact.is_disjoint(&names(3)) && exact.is_disjoint(&names(4)));
    assert!(!calls[4]["messages"].to_string().contains(KEY));
    assert!(session.history().turns[0].entries.iter().any(|entry| matches!(
        entry, Entry::Tool {result, ..} if result.contains("memory_context_pending") && !result.contains(ANSWER)
    )));
    let operations = directory.join("memory-context/operations");
    assert_eq!(fs::read_dir(operations).unwrap().count(), 2);

    ProfileSettings::update(
        home,
        json!({"memory_context_enabled":false}).as_object().unwrap(),
    )
    .unwrap();
    let direct = backend("direct").tools();
    assert!(direct.contains(&MemoryTool::Query) && !direct.contains(&MemoryTool::Context));
    server.abort();
}
