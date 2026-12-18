use axum::{Json, Router, extract::State, response::{Sse, sse::Event as SseEvent}, routing::post};
use futures_util::stream;
use mercury_engine::{CancellationToken, Config, Entry, Session, Status, models::GenerationOptions};
use serde_json::{Value, json};
use std::{convert::Infallible, sync::{Arc, Mutex}};
use tempfile::tempdir;

type Requests = Arc<Mutex<Vec<Value>>>;

#[tokio::test]
async fn mounted_provider_modules_read_only_their_bound_profile() {
    use mercury_engine::credentials::EndpointStore;
    use mercury_gateway::{GatewayConfig, GatewayHost, client::{ClientOptions, GatewayClient}};
    use std::{fs, path::Path};

    // Isolate process variables and give the child a conflicting default home
    // and working directory without mutating other tests' environment.
    let marker = "TEST_MOUNTED_PROVIDER_CHILD";
    if std::env::var_os(marker).is_none() {
        let root = tempdir().unwrap();
        fs::write(root.path().join(".env"), "CPA_LOCAL_API_KEY=default-fixture\n").unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        for key in ["MERCURY_PROVIDER_KIND", "MERCURY_BASE_URL", "MERCURY_MODEL",
            "MERCURY_API_KEY", "CPA_LOCAL_API_KEY", "CPA_LOCAL_BASE_URL"] {
            child.env_remove(key);
            if let Some(alias) = mercury_engine::environment::legacy(key) {
                child.env_remove(alias);
            }
        }
        let status = child.args(["--exact", "mounted_provider_modules_read_only_their_bound_profile"])
            .current_dir(root.path()).env(marker, "1").env("MERCURY_DATA_DIR", root.path())
            .status().unwrap();
        assert!(status.success());
        return;
    }

    mercury_cliproxyapi_plugin::register();
    let alpha = tempdir().unwrap();
    let beta = tempdir().unwrap();
    let write = |home: &Path, key: &str| {
        fs::write(home.join(".env"), format!("CPA_LOCAL_API_KEY={key}\n")).unwrap();
    };
    write(alpha.path(), "alpha-fixture");
    write(beta.path(), "beta-fixture");
    assert!(Config::from_env().api_key == "default-fixture");
    assert!(Config::from_profile_env(None).api_key.is_empty());
    assert!(EndpointStore::open(Path::new("providers")).unwrap().config("cpa-local").is_err());
    let a = GatewayConfig::for_profile(alpha.path());
    let b = GatewayConfig::for_profile(beta.path());
    assert!(a.provider.api_key == "alpha-fixture");
    assert!(b.provider.api_key == "beta-fixture");
    let host = GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let first = host.start_profile(a).await.unwrap();
    let second = host.start_profile(b).await.unwrap();
    for profile in [first, second] {
        let client = GatewayClient::new(ClientOptions::default());
        profile.connect(&client).await.unwrap();
        let value = client.request("provider.get", json!({})).await.unwrap();
        assert_eq!(value["source"], "profile");
        assert_eq!(value["has_key"], true);
        assert!(!value.to_string().contains("-fixture"));
        client.close();
    }
    let store = EndpointStore::open(&alpha.path().join("providers")).unwrap();
    let old = store.snapshot().unwrap();
    write(alpha.path(), "rotated-fixture");
    assert!(old.config("cpa-local").unwrap().api_key == "alpha-fixture");
    assert!(store.snapshot().unwrap().config("cpa-local").unwrap().api_key == "rotated-fixture");
    fs::remove_file(alpha.path().join(".env")).unwrap();
    assert!(GatewayConfig::for_profile(alpha.path()).provider.api_key.is_empty());
    assert!(GatewayConfig::for_profile(beta.path()).provider.api_key == "beta-fixture");
    assert!(Config::from_profile_env(None).api_key.is_empty());
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn provider_fallbacks_reach_messaging_and_scheduled_turns() {
    mercury_cliproxyapi_plugin::register();
    use axum::{http::StatusCode, response::IntoResponse};
    use mercury_engine::{ProviderKind, TurnControls, credentials::EndpointStore, settings::ProfileSettings};

    let main_calls = Requests::default();
    let backup_calls = Requests::default();
    let main = Router::new()
        .route("/v1/models", axum::routing::get(|| async { Json(json!({"data":[{"id":"devin/primary"}]})) }))
        .route("/v1/chat/completions", post(|State(calls): State<Requests>, Json(body): Json<Value>| async move {
            calls.lock().unwrap().push(body);
            StatusCode::TOO_MANY_REQUESTS
        }))
        .with_state(main_calls.clone());
    let backup = Router::new()
        .route("/v1/chat/completions", post(|State(calls): State<Requests>, Json(body): Json<Value>| async move {
            calls.lock().unwrap().push(body);
            let event = json!({"choices":[{"index":0,"delta":{"content":"backup answer"},"finish_reason":"stop"}]});
            Sse::new(stream::iter([Ok::<_, Infallible>(SseEvent::default().data(event.to_string())),
                Ok(SseEvent::default().data("[DONE]"))])).into_response()
        }))
        .with_state(backup_calls.clone());
    let one = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let two = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary = Config {
        base_url: format!("http://{}/v1", one.local_addr().unwrap()),
        model: "devin/primary".into(), kind: ProviderKind::CliProxyApi, ..Default::default()
    };
    let backup_url = format!("http://{}/v1", two.local_addr().unwrap());
    let servers = [tokio::spawn(axum::serve(one, main).into_future()), tokio::spawn(axum::serve(two, backup).into_future())];
    let profile = tempdir().unwrap();
    let work = tempdir().unwrap();
    EndpointStore::open(&profile.path().join("providers")).unwrap().save(Some("backup"), "Backup", &Config {
        base_url: backup_url, model: "backup".into(), ..Default::default()
    }).unwrap();
    ProfileSettings::update(profile.path(), json!({
        "fallback_providers":[{"provider":"endpoint:backup","model":"backup"}]
    }).as_object().unwrap()).unwrap();
    let (events, _receive) = async_channel::unbounded();
    for (index, origin) in ["channel", "scheduled", "legacy-telegram", "pinned"].into_iter().enumerate() {
        let directory = tempdir().unwrap();
        let mut session = match origin {
            "scheduled" => Session::open_scheduled(directory.path(), work.path(), profile.path()),
            "legacy-telegram" => Session::open_text_only(directory.path(), Some(work.path()), profile.path()),
            _ => Session::open_channel(directory.path(), profile.path()),
        }.unwrap();
        let controls = TurnControls { model_route_pinned: origin == "pinned", ..Default::default() };
        let mut config = primary.clone();
        config.api_key = format!("fixture-primary-{index}");
        let options = GenerationOptions { max_output_tokens: Some(24), ..Default::default() };
        session.run_controlled_turn(config, options, format!("Prompt for {origin}"), vec![], events.clone(), CancellationToken::new(), controls).await.unwrap();
        let turn = session.history().turns.last().unwrap();
        if origin == "pinned" {
            assert!(matches!(&turn.status, Status::Failed(_)), "{:?}", turn.status);
        } else {
            assert_eq!(turn.status, Status::Complete);
            assert_eq!(turn.model, "backup");
        }
    }
    assert_eq!(main_calls.lock().unwrap().len(), 4);
    let backups = backup_calls.lock().unwrap();
    assert_eq!(backups.len(), 3);
    assert!(backups.iter().all(|request| request["model"] == "backup"));
    assert!(backups.iter().all(|request| request["max_tokens"] == 24));
    for server in servers { server.abort(); }
}

#[tokio::test]
async fn provider_fallback_keeps_completed_tools_and_restores_primary_next_turn() {
    mercury_cliproxyapi_plugin::register();
    use axum::{http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::get};
    use mercury_engine::{ProviderKind, credentials::EndpointStore, settings::ProfileSettings};

    fn sse(chunks: Vec<Value>) -> Response {
        let chunks = chunks.into_iter().map(|value| Ok::<_, Infallible>(SseEvent::default().data(value.to_string())))
            .chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))));
        Sse::new(stream::iter(chunks)).into_response()
    }

    let primary_requests = Requests::default();
    let primary = Router::new().route("/v1/chat/completions", post(|State(seen): State<Requests>, headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["authorization"], "Bearer fallback-test-primary-key");
        let step = {
            let mut seen = seen.lock().unwrap();
            let step = seen.len();
            seen.push(body);
            step
        };
        match step {
            0 => sse(vec![json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"clock-1","type":"function","function":{"name":"get_current_time","arguments":"{}"}}]},"finish_reason":"tool_calls"}]})]),
            1 => (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":{"message":"No remaining quota"}}))).into_response(),
            2 => sse(vec![json!({"choices":[{"index":0,"delta":{"content":"Primary recovered."},"finish_reason":"stop"}]})]),
            3 => sse(vec![
                json!({"choices":[{"index":0,"delta":{"content":"Started."}}]}),
                json!({"error":{"type":"overloaded_error","message":"Busy"}}),
            ]),
            4 => (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3600")],
                Json(json!({"error":{"message":"Daily quota exhausted"}}))).into_response(),
            _ => panic!("Unexpected request to primary"),
        }
    })).with_state(primary_requests.clone());
    let primary_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_url = format!("http://{}/v1", primary_listener.local_addr().unwrap());
    let primary_server = tokio::spawn(async move { axum::serve(primary_listener, primary).await.unwrap() });

    let fallback_requests = Requests::default();
    let backup = Router::new()
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"devin/backup","owned_by":"cognition","max_output_tokens":12}]})) }))
        .route("/v1/chat/completions", post(|State(seen): State<Requests>, headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer fallback-test-backup-key");
            seen.lock().unwrap().push(body);
            sse(vec![json!({"choices":[{"index":0,"delta":{"content":"The fallback received the tool result."},"finish_reason":"stop"}]})])
        })).with_state(fallback_requests.clone());
    let backup_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup_url = format!("http://{}/v1", backup_listener.local_addr().unwrap());
    let backup_server = tokio::spawn(async move { axum::serve(backup_listener, backup).await.unwrap() });

    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    let vault = EndpointStore::open(&profile.path().join("providers")).unwrap();
    vault.save(Some("backup"), "Dev fixture", &Config {
        base_url: backup_url, api_key: "fallback-test-backup-key".into(),
        model: "devin/backup".into(), kind: ProviderKind::CliProxyApi, ..Default::default()
    }).unwrap();
    ProfileSettings::update(profile.path(), json!({
        "approval_mode":"off", "memory_provider":"off",
        "fallback_providers":[{"provider":"endpoint:backup","model":"devin/backup","provider_group":"devin","api_mode":"chat_completions"}],
    }).as_object().unwrap()).unwrap();
    let primary = Config { base_url: primary_url, model: "primary".into(), api_key: "fallback-test-primary-key".into(), ..Default::default() };
    let mut session = Session::open_for_profile(chat.path(), Some(workspace.path()), profile.path()).unwrap();
    let (events, _rx) = async_channel::unbounded();
    let options = GenerationOptions { max_output_tokens: Some(24), ..Default::default() };
    session.turn_with_options(primary.clone(), options, "Use the clock. Fixture text contains fallback-test-primary-key.".into(),
        vec![], events.clone(), CancellationToken::new()).await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert_eq!(turn.model, "devin/backup");
    assert_eq!(turn.entries.iter().filter(|entry| matches!(entry, Entry::Tool { .. })).count(), 1);
    {
        let requests = fallback_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request["model"], "devin/backup");
        assert_eq!(request["max_tokens"], 12);
        assert!(!request.to_string().contains("fallback-test-primary-key"));
        assert!(request["messages"].as_array().unwrap().iter().any(|message|
            message["role"] == "tool" && message["tool_call_id"] == "clock-1"));
    }
    session.turn(primary.clone(), "Try the primary again".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[1].model, "primary");
    assert_eq!(session.history().turns[1].status, Status::Complete);
    session.turn(primary.clone(), "Return a partial stream".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert!(matches!(session.history().turns[2].status, Status::Failed(_)));
    assert_eq!(fallback_requests.lock().unwrap().len(), 1);
    session.turn(primary.clone(), "Hit the quota window".into(), events.clone(), CancellationToken::new()).await.unwrap();
    session.turn(primary, "Use the fallback during the quota window".into(), events, CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[3].model, "devin/backup");
    assert_eq!(session.history().turns[4].model, "devin/backup");
    assert_eq!(session.history().turns[4].status, Status::Complete);
    let requests = primary_requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[..2].iter().all(|request| request["max_tokens"] == 24));
    assert_eq!(fallback_requests.lock().unwrap().len(), 3);
    primary_server.abort();
    backup_server.abort();
}


#[tokio::test]
async fn cliproxyapi_responses_preserves_reasoning_through_tools_and_reopen() {
    mercury_cliproxyapi_plugin::register();
    use axum::{http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::get};
    use mercury_engine::ProviderKind;

    fn reasoning(id: &str) -> Value {
        json!({"type":"reasoning","id":id,"summary":[],"encrypted_content":format!("sealed-{id}")})
    }

    async fn respond(State(requests): State<Requests>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
        let step = {
            let mut sent = requests.lock().unwrap();
            let step = sent.len();
            sent.push(json!({"key":headers["authorization"].to_str().unwrap(),"body":body}));
            step
        };
        if step == 4 {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":{
                "message":"The encrypted content for item rs-before-tool could not be verified."
            }}))).into_response();
        }
        let output = match step {
            0 => vec![
                reasoning("rs-before-tool"),
                json!({"type":"function_call","call_id":"read-1","name":"read_file",
                    "arguments":"{\"path\":\"fixture.txt\"}"}),
            ],
            1 => vec![
                reasoning("rs-after-tool"),
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Read the file."}]}),
            ],
            _ => vec![
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Continued."}]}),
            ],
        };
        let mut events = output.iter().map(|item| {
            Ok::<_, Infallible>(SseEvent::default().data(json!({"type":"response.output_item.done","item":item}).to_string()))
        }).collect::<Vec<_>>();
        events.push(Ok(SseEvent::default().data(json!({"type":"response.completed","response":{"output":output}}).to_string())));
        Sse::new(stream::iter(events)).into_response()
    }

    let requests = Requests::default();
    let app = Router::new()
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"grok-fixture","owned_by":"xai"}]})) }))
        .route("/v1/responses", post(respond))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    std::fs::write(workspace.path().join("fixture.txt"), "scoped fixture content").unwrap();
    mercury_engine::settings::ProfileSettings::update(profile.path(), json!({
        "approval_mode":"off","memory_provider":"off","redact_secrets":true,
    }).as_object().unwrap()).unwrap();
    let config = Config {
        base_url: format!("http://{address}/v1"),
        model: "grok-fixture".into(),
        api_key: "fixture-proxy-key".into(),
        kind: ProviderKind::CliProxyApi,
        commandcode_env_zdr: None,
        cliproxyapi: None,
    };
    let open = || Session::open_for_profile(chat.path(), Some(workspace.path()), profile.path()).unwrap();
    let (output, _events) = async_channel::unbounded();
    for (prompt, config) in [
        ("Read fixture.txt", config.clone()),
        ("What did you read?", config.clone()),
        ("Use another proxy key", Config { api_key: "second-fixture-key".into(), ..config.clone() }),
        ("The proxy moved to a different upstream account", config.clone()),
        ("Continue once more", config),
    ] {
        let mut session = open();
        session.turn(config, prompt.into(), output.clone(), CancellationToken::new()).await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    }
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 7);
    for request in sent.iter() {
        assert_eq!(request["body"]["include"], json!(["reasoning.encrypted_content"]));
    }
    let input = sent[1]["body"]["input"].as_array().unwrap();
    let offset = input.iter().position(|item| *item == reasoning("rs-before-tool")).unwrap();
    assert_eq!(input[offset+1]["type"], "function_call");
    assert_eq!(input[offset+2]["type"], "function_call_output");
    assert_eq!(input[offset+2]["call_id"], "read-1");
    assert!(input[offset+2]["output"].as_str().unwrap().contains("scoped fixture content"));
    let input = sent[2]["body"]["input"].as_array().unwrap();
    let offset = input.iter().position(|item| *item == reasoning("rs-after-tool")).unwrap();
    assert_eq!(input[offset+1]["role"], "assistant");
    assert_eq!(sent[3]["key"], "Bearer second-fixture-key");
    let contains_reasoning = |index: usize| sent[index]["body"]["input"].as_array().unwrap()
        .iter().any(|item| item["type"] == "reasoning");
    assert!(!contains_reasoning(3));
    assert!(contains_reasoning(4));
    assert!(!contains_reasoning(5), "The retry must remove the rejected items");
    assert!(!contains_reasoning(6), "The stale items must stay cleared after reopening");
    let filtered = sent[4]["body"]["input"].as_array().unwrap().iter()
        .filter(|item| item["type"] != "reasoning").cloned().collect::<Vec<_>>();
    assert_eq!(sent[5]["body"]["input"], json!(filtered));
    server.abort();
}


#[tokio::test]
async fn imported_route_keeps_url_wire_effort_and_billing_identity() {
    use axum::http::HeaderMap;
    use mercury_engine::models::GenerationOptions;
    use std::fs;
    mercury_cliproxyapi_plugin::register();

    let requests = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/source/v1/models", axum::routing::get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer cpa-import-source");
            Json(json!({"data":[{"id":"claude/imported","owned_by":"anthropic"}]}))
        }))
        .route("/selected/v1/chat/completions", post(
            |State(seen): State<Requests>, headers: HeaderMap, Json(body): Json<Value>| async move {
                seen.lock().unwrap().push(json!({"key":headers["authorization"].to_str().unwrap(), "body":body}));
                let event = json!({"choices":[{"index":0,"delta":{"content":"imported route"},"finish_reason":"stop"}]});
                Sse::new(stream::iter([
                    Ok::<_, Infallible>(SseEvent::default().data(event.to_string())),
                    Ok(SseEvent::default().data("[DONE]")),
                ]))
            },
        )).with_state(requests.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let profile = tempdir().unwrap();
    fs::write(profile.path().join("config.yaml"), format!(r#"
cliproxyapi:
  instances:
    work:
      base_url: {root}/source/v1
      key_env: CPA_IMPORT_SOURCE
      route_via: {root}/billing
      route_key_env: CPA_IMPORT_DEFAULT
      groups:
        claude: {{route_key_env: CPA_IMPORT_GROUP, api_mode: ""}}
model:
  provider: cpa-work-claude
  default: claude/imported
  base_url: {root}/selected/v1
  api_mode: chat_completions
agent:
  reasoning_effort: high
"#)).unwrap();
    let keys = profile.path().join(".env");
    fs::write(&keys, "CPA_IMPORT_SOURCE=cpa-import-source\nCPA_IMPORT_DEFAULT=cpa-import-default\nCPA_IMPORT_GROUP=\n").unwrap();

    let room = tempdir().unwrap();
    let mut session = Session::open_text_only(room.path(), None, profile.path()).unwrap();
    let (events, _rx) = async_channel::unbounded();
    let options = GenerationOptions { provider_group: Some("claude".into()), ..Default::default() };
    session.turn_with_options(
        Config::from_profile_env(Some(profile.path())), options.clone(), "Check the imported route".into(),
        vec![], events.clone(), CancellationToken::new(),
    ).await.unwrap();
    assert!(matches!(&session.history().turns[0].status, Status::Failed(reason) if reason.contains("CPA_IMPORT_GROUP")));
    assert!(requests.lock().unwrap().is_empty());

    fs::write(&keys, "CPA_IMPORT_SOURCE=cpa-import-source\nCPA_IMPORT_DEFAULT=\nCPA_IMPORT_GROUP=cpa-import-group\n").unwrap();
    session.turn_with_options(
        Config::from_profile_env(Some(profile.path())), options, "Check the selected wire".into(),
        vec![], events, CancellationToken::new(),
    ).await.unwrap();
    assert_eq!(session.history().turns[1].status, Status::Complete);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["key"], "Bearer cpa-import-group");
    assert_eq!(requests[0]["body"]["reasoning_effort"], "high");
    assert_eq!(requests[0]["body"]["model"], "claude/imported");
    server.abort();
}

#[tokio::test]
async fn imported_fallback_reuses_the_native_chain_and_an_empty_native_list_wins() {
    use axum::{http::{HeaderMap, StatusCode}, routing::get};
    use mercury_engine::settings::ProfileSettings;
    use std::fs;
    mercury_cliproxyapi_plugin::register();

    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/primary/v1/chat/completions", post(|| async { StatusCode::TOO_MANY_REQUESTS }))
        .route("/backup/v1/models", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer cpa-import-fallback-source");
            Json(json!({"data":[{"id":"devin/fallback","owned_by":"cognition"}]}))
        }))
        .route("/exact/v1/chat/completions", post(
            |State(seen): State<Requests>, headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer cpa-import-fallback-group");
                seen.lock().unwrap().push(body);
                let event = json!({"choices":[{"index":0,"delta":{"content":"fallback accepted"},"finish_reason":"stop"}]});
                Sse::new(stream::iter([
                    Ok::<_, Infallible>(SseEvent::default().data(event.to_string())),
                    Ok(SseEvent::default().data("[DONE]")),
                ]))
            },
        )).with_state(seen.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let profile = tempdir().unwrap();
    fs::write(profile.path().join("config.yaml"), format!(r#"
cliproxyapi:
  instances:
    backup:
      base_url: {root}/backup
      key_env: CPA_FALLBACK_SOURCE
      route_via: {root}/billing
      route_key_env: CPA_FALLBACK_DEFAULT
      groups:
        devin: {{route_key_env: CPA_FALLBACK_GROUP}}
fallback_providers:
  - provider: cpa-backup-devin
    model: devin/fallback
    api_mode: chat_completions
    base_url: {root}/exact/v1
"#)).unwrap();
    fs::write(
        profile.path().join(".env"),
        "CPA_FALLBACK_SOURCE=cpa-import-fallback-source\nCPA_FALLBACK_DEFAULT=\nCPA_FALLBACK_GROUP=cpa-import-fallback-group\n",
    ).unwrap();
    let primary = Config { base_url: format!("{root}/primary/v1"), model: "primary".into(), ..Default::default() };
    let (events, _rx) = async_channel::unbounded();
    let room = tempdir().unwrap();
    let mut session = Session::open_text_only(room.path(), None, profile.path()).unwrap();
    session.turn(primary.clone(), "Exercise the imported fallback".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_eq!(session.history().turns.last().unwrap().model, "devin/fallback");
    assert_eq!(seen.lock().unwrap().len(), 1);

    ProfileSettings::update(profile.path(), json!({"fallback_providers":[]}).as_object().unwrap()).unwrap();
    let room = tempdir().unwrap();
    let mut session = Session::open_text_only(room.path(), None, profile.path()).unwrap();
    session.turn(primary, "Respect the empty native chain".into(), events, CancellationToken::new()).await.unwrap();
    assert!(matches!(session.history().turns.last().unwrap().status, Status::Failed(_)));
    assert_eq!(seen.lock().unwrap().len(), 1);
    server.abort();
}


#[tokio::test]
async fn first_turn_uses_the_public_wire_while_picker_waits_on_management() {
    use axum::routing::get;
    use mercury_engine::{ProviderKind, cliproxyapi::CliproxyApiOptions, models};
    use std::time::Duration;
    use tokio::sync::Notify;
    mercury_cliproxyapi_plugin::register();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/models", get(|| async {
            Json(json!({"data":[{"id":"claude/cold","owned_by":"anthropic"}]}))
        }))
        .route("/v8/management/credentials", get({
            let (entered, release) = (entered.clone(), release.clone());
            move || {
                let (entered, release) = (entered.clone(), release.clone());
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"files":[]}))
                }
            }
        }))
        .route("/v1/messages", post(|| async {
            ([("content-type", "text/event-stream")], concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\"}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"Messages used\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n",
            ))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut options = CliproxyApiOptions::default();
    options.management_api_key = "cold-fixture-management".into();
    let config = Config {
        base_url: root,
        model: "claude/cold".into(),
        kind: ProviderKind::CliProxyApi,
        api_key: "cold-fixture-client".into(),
        commandcode_env_zdr: None,
        cliproxyapi: Some(Arc::new(options)),
    };
    let picker_config = config.clone();
    let picker = tokio::spawn(async move { models::list_catalog(picker_config, true).await });
    tokio::time::timeout(Duration::from_secs(3), entered.notified()).await.unwrap();
    let home = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let mut session = Session::open_text_only(chat.path(), None, home.path()).unwrap();
    let (events, _rx) = async_channel::unbounded();
    let turn = tokio::time::timeout(
        Duration::from_secs(3),
        session.turn(config, "Check the cold wire".into(), events, CancellationToken::new()),
    ).await;
    release.notify_one();
    turn.expect("inference must not wait for the management response").unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_eq!(picker.await.unwrap().unwrap()[0].id, "claude/cold");
    server.abort();
}

#[tokio::test]
async fn delegated_turns_use_the_imported_delegation_chain_and_respect_empty_override() {
    use axum::{http::StatusCode, response::{IntoResponse, Response}, routing::get};
    use std::fs;
    mercury_cliproxyapi_plugin::register();

    fn reply(event: Value) -> Response {
        Sse::new(stream::iter([
            Ok::<_, Infallible>(SseEvent::default().data(event.to_string())),
            Ok(SseEvent::default().data("[DONE]")),
        ])).into_response()
    }

    let fallback_calls = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/primary/v1/chat/completions", post(|Json(body): Json<Value>| async move {
            let messages = body["messages"].as_array().unwrap();
            let first_user = messages.iter().find(|message| message["role"] == "user")
                .and_then(|message| message["content"].as_str()).unwrap();
            if first_user.starts_with("You are a subagent") {
                return StatusCode::TOO_MANY_REQUESTS.into_response();
            }
            if messages.last().is_some_and(|message| message["role"] == "tool") {
                return reply(json!({"choices":[{"index":0,"delta":{"content":"Delegation reviewed."},"finish_reason":"stop"}]}));
            }
            let arguments = json!({"tasks":[{"goal":"Run the delegated profile check"}]}).to_string();
            reply(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"delegate-fixture","type":"function",
                "function":{"name":"delegate_task","arguments":arguments}}]},"finish_reason":"tool_calls"}]}))
        }))
        .route("/fallback/v1/models", get(|| async {
            Json(json!({"data":[{"id":"devin/chat","owned_by":"devin"},{"id":"devin/delegation","owned_by":"devin"}]}))
        }))
        .route("/fallback/v1/chat/completions", post(
            |State(seen): State<Requests>, Json(body): Json<Value>| async move {
                seen.lock().unwrap().push(body);
                reply(json!({"choices":[{"index":0,"delta":{"content":"Delegation fallback answered."},"finish_reason":"stop"}]}))
            },
        )).with_state(fallback_calls.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let profile = tempdir().unwrap();
    fs::write(profile.path().join(".env"), "CPA_DELEGATION_SOURCE=delegation-fixture-key\n").unwrap();
    let primary = Config { base_url: format!("{root}/primary/v1"), model: "primary".into(), ..Default::default() };
    let (events, _rx) = async_channel::unbounded();
    for delegated in [r#"[{provider: cpa-backup-devin, model: devin/delegation}]"#, "[]"] {
        fs::write(profile.path().join("config.yaml"), format!(r#"
cliproxyapi:
  instances:
    backup:
      base_url: {root}/fallback
      key_env: CPA_DELEGATION_SOURCE
fallback_providers:
  - {{provider: cpa-backup-devin, model: devin/chat}}
delegation:
  fallback_providers: {delegated}
"#)).unwrap();
        let room = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let mut session = Session::open_for_profile(room.path(), Some(workspace.path()), profile.path()).unwrap();
        session.turn(primary.clone(), "Delegate the fixture task".into(), events.clone(), CancellationToken::new()).await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
        let calls = fallback_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["model"], "devin/delegation");
    }
    server.abort();
}
