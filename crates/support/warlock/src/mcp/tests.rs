use super::*;
use rmcp::ServerHandler;
use rmcp::model::{CallToolResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool};
use rmcp::service::RoleServer;

struct Peer;

impl ServerHandler for Peer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("warlock", TOOLSET_VERSION))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(
            catalog()
                .iter()
                .map(|operation| {
                    Tool::new(
                        operation.name.clone(),
                        operation.description.clone(),
                        operation.input_schema.as_object().unwrap().clone(),
                    )
                })
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let response = match request.name.as_ref() {
            "forms" => {
                if !context.peer.peer_info().is_some_and(|info| {
                    info.capabilities
                        .elicitation
                        .as_ref()
                        .is_some_and(|elicitation| elicitation.form.is_some())
                }) {
                    return Err(ErrorData::invalid_request(
                        "Missing form elicitation capability",
                        None,
                    ));
                }
                let mut decisions = Vec::new();
                for form in args["forms"].as_array().unwrap() {
                    let form = serde_json::from_value(form.clone()).unwrap();
                    let result = context.peer.create_elicitation(form).await.unwrap();
                    decisions.push(result.action);
                }
                CallToolResult::structured(json!({"decisions":decisions}))
            }
            "error" => CallToolResult::structured_error(json!({"error":"fixture error"})),
            "unstructured" => CallToolResult::success(Vec::new()),
            "array" => CallToolResult::structured(json!([])),
            "warlock_lexicon_watch_start" => {
                CallToolResult::structured(json!({"running":args["running"]}))
            }
            "warlock_lexicon_watch_stop" => CallToolResult::structured(json!({"running":false})),
            _ => CallToolResult::structured(args),
        };
        Ok(response.into())
    }
}

async fn connect() -> (ManagedServer, RunningService<RoleServer, Peer>) {
    let (remote, local) = tokio::io::duplex(64 * 1024);
    let (remote, local) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(Peer.serve(remote), Client::default().serve(local))
    })
    .await
    .expect("MCP fixture initialized");
    let service = local.unwrap();
    let info = service.peer_info().unwrap();
    verify_peer(&info.protocol_version, info.server_info.as_ref()).unwrap();
    verify_tools(&service.list_tools(None).await.unwrap()).unwrap();
    (
        ManagedServer {
            service,
            granted: Arc::new(|| true),
            watch_grant: None,
        },
        remote.unwrap(),
    )
}

fn args(value: Value) -> JsonObject {
    value.as_object().unwrap().clone()
}

#[tokio::test]
async fn rejects_protocol_identity_and_catalog_drift() {
    let (server, _peer) = connect().await;
    let hello = server.service.peer_info().unwrap();
    assert!(verify_peer(&ProtocolVersion::V_2025_06_18, hello.server_info.as_ref()).is_err());
    for wrong in [
        None,
        Some(Implementation::new("other", TOOLSET_VERSION)),
        Some(Implementation::new("warlock", "99")),
    ] {
        assert!(verify_peer(&hello.protocol_version, wrong.as_ref()).is_err());
    }
    let tools = server.service.list_tools(None).await.unwrap();
    let mut paginated = tools.clone();
    paginated.next_cursor = Some("next".into());
    assert!(verify_tools(&paginated).is_err());
    let mut extra = tools.clone();
    extra.tools.push(extra.tools[0].clone());
    assert!(verify_tools(&extra).is_err());
    for (field, value) in [
        ("name", json!("unlisted")),
        ("description", json!("unexpected")),
        ("inputSchema", json!({"type":"object"})),
    ] {
        let mut changed = serde_json::to_value(&tools).unwrap();
        changed["tools"][0][field] = value;
        assert!(
            verify_tools(&serde_json::from_value(changed).unwrap()).is_err(),
            "{field}"
        );
    }
}

#[tokio::test]
async fn requires_a_matching_empty_form_once_before_success() {
    let (mut server, _peer) = connect().await;
    assert!(!server.is_closed());
    let review = json!({"effect":"fixture"});
    let message = approval_message("forms", &review);
    let empty = |message: &str| json!({"mode":"form","message":message,"requestedSchema":{"type":"object","properties":{}}});
    let mut input = empty(&message);
    input["requestedSchema"]["properties"]["field"] = json!({"type":"string"});
    let mut required = empty(&message);
    required["requestedSchema"]["required"] = json!(["field"]);
    let forms = json!({"forms":[empty("different prompt"), input, required, empty(&message), empty(&message)]});
    let result = server
        .call(
            "forms",
            args(forms),
            Some(Approval::new("forms", &review, async { true })),
        )
        .await
        .unwrap();
    assert_eq!(
        result,
        (
            true,
            json!({"decisions":["decline","decline","decline","accept","decline"]})
        )
    );
    let error = server
        .call(
            "probe",
            JsonObject::new(),
            Some(Approval::new("probe", &review, async { true })),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("without the required approval"));
    assert_eq!(
        server.call("error", JsonObject::new(), None).await.unwrap(),
        (false, json!({"error":"fixture error"}))
    );
    assert!(
        server
            .call("unstructured", JsonObject::new(), None)
            .await
            .unwrap_err()
            .to_string()
            .contains("structured")
    );
    assert!(server.call("array", JsonObject::new(), None).await.is_err());
}

#[tokio::test]
async fn watcher_polling_follows_the_active_grant() {
    let (mut server, _peer) = connect().await;
    let granted = Arc::new(AtomicBool::new(true));
    let grant = granted.clone();
    server.granted = Arc::new(move || grant.load(Ordering::Acquire));
    server
        .call(
            "warlock_lexicon_watch_start",
            args(json!({"running":false})),
            None,
        )
        .await
        .unwrap();
    assert!(server.watch_grant.is_none());
    server
        .call(
            "warlock_lexicon_watch_start",
            args(json!({"running":true})),
            None,
        )
        .await
        .unwrap();
    let watcher = server.watch_grant.as_ref().unwrap().abort_handle().id();
    server
        .call(
            "warlock_lexicon_watch_start",
            args(json!({"running":true})),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        server.watch_grant.as_ref().unwrap().abort_handle().id(),
        watcher
    );
    server
        .call("warlock_lexicon_watch_stop", JsonObject::new(), None)
        .await
        .unwrap();
    assert!(server.watch_grant.is_none());
    server
        .call(
            "warlock_lexicon_watch_start",
            args(json!({"running":true})),
            None,
        )
        .await
        .unwrap();
    granted.store(false, Ordering::Release);
    assert!(server.call("probe", JsonObject::new(), None).await.is_err());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !server.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn tool_specs_match_the_linked_catalog() {
    let specs = crate::tool_specs().collect::<Vec<_>>();
    assert_eq!(specs.len(), catalog().len());
    for (spec, operation) in specs.iter().zip(catalog()) {
        assert_eq!(spec["function"]["name"], operation.name);
        assert_eq!(spec["function"]["parameters"], operation.input_schema);
    }
}
