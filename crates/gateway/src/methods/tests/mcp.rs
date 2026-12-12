use super::*;
use axum::{Json, Router, response::IntoResponse, routing::post};

/// A two-tool MCP server over streamable HTTP, answering without credentials.
async fn fixture_mcp_server() -> String {
    let route = post(|Json(msg): Json<Value>| async move {
        let reply = |result: Value| Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response();
        match msg["method"].as_str().unwrap_or_default() {
            "initialize" => reply(json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
            "tools/list" => reply(json!({"tools":[
                {"name":"read_file","description":"Read a file","inputSchema":{"type":"object","required":["path"]}},
                {"name":"write_file","description":"Write a file","inputSchema":{"type":"object"}},
            ]})),
            _ => axum::http::StatusCode::ACCEPTED.into_response(),
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
    url
}

async fn start_gateway(dir: &std::path::Path) -> RunningGateway {
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    Gateway::start(GatewayConfig::new(dir, config)).await.unwrap()
}

#[tokio::test]
async fn status_derives_from_the_saved_connector_and_settings() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let empty = call("mcp.servers.status", json!({})).await.unwrap();
    assert_eq!(empty["servers"], json!([]));
    assert!(empty["checked_at"].as_i64().is_some_and(|at| at > 0));

    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1234/mcp", "", false).unwrap();
    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let row = &status["servers"][0];
    assert_eq!(row["name"], "mcp");
    assert_eq!(row["transport"], "http");
    assert_eq!(row["tools"], 0);
    assert_eq!(row["connected"], false);
    assert_eq!(row["disabled"], false);
    assert_eq!(row["status"], "configured");
    assert_eq!(row["source"], "profile");

    let changes = json!({"mcp_tools": false});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let row = &call("mcp.servers.status", json!({})).await.unwrap()["servers"][0];
    assert_eq!(row["disabled"], true);
    assert_eq!(row["status"], "disabled");
}

#[tokio::test]
async fn test_probes_the_connector_with_a_real_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();
    for params in [json!({"name":"mcp"}), json!({"name":"mcp","refresh":true})] {
        let tested = call("mcp.servers.test", params).await.unwrap();
        assert_eq!(tested["ok"], true, "{tested}");
        assert_eq!(tested["oauth_needed"], false);
        let tools = tested["tools"].as_array().unwrap();
        let read = tools.iter().find(|tool| tool["name"] == "read_file").expect("read_file reported");
        assert_eq!(read["description"], "Read a file");
        assert!(read["schema_chars"].as_u64().is_some_and(|chars| chars > 0));
        assert!(tools.iter().any(|tool| tool["name"] == "write_file"));
    }
}

#[tokio::test]
async fn test_reports_transport_failure_and_unknown_servers() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Nothing listens on port 1: a precise failure, never a fake success.
    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1/mcp", "", false).unwrap();
    let tested = call("mcp.servers.test", json!({"name":"mcp"})).await.unwrap();
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["tools"], json!([]));
    assert!(tested["error"].as_str().is_some_and(|error| !error.is_empty()), "{tested}");

    let unknown = call("mcp.servers.test", json!({"name":"no_such_server"})).await.unwrap_err();
    assert_eq!(unknown.code, 4064);
    assert!(unknown.message.contains("no_such_server"), "{}", unknown.message);

    let unnamed = call("mcp.servers.test", json!({})).await.unwrap_err();
    assert_ne!(unnamed.code, -32601);
    let blank = call("mcp.servers.test", json!({"name":"  "})).await.unwrap_err();
    assert_ne!(blank.code, -32601);
}

#[tokio::test]
async fn plugin_servers_report_status_and_refuse_a_named_probe() {
    use mercury_engine::plugins::{CatalogEntry, Installed, PluginProvenance, PluginSource};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let checkout = root.join("plugins/portable-fixture");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("plugin.json"), r#"{"name":"portable-fixture"}"#).unwrap();
    fs::write(checkout.join("mcp.json"), r#"{"mcpServers":{"fixture":{"type":"streamable-http","url":"http://127.0.0.1:1/mcp"}}}"#).unwrap();
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/portable".into(),
        sha: "f".repeat(40),
        ..Default::default()
    }).unwrap();
    let record = Installed {
        name: "portable-fixture".into(), sha: source.commit.clone(), enabled: true,
        servers: vec!["fixture".into()],
        provenance: Some(PluginProvenance::capture(source, &checkout, &[], None).unwrap()),
        ..Default::default()
    };
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&[record]).unwrap()).unwrap();

    let gateway = start_gateway(root).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let row = status["servers"].as_array().unwrap().iter()
        .find(|row| row["name"] == "fixture").expect("plugin server row");
    assert_eq!(row["source"], "plugin");
    assert_eq!(row["plugin"], "portable-fixture");
    assert_eq!(row["connected"], false);
    assert_eq!(row["disabled"], false);
    assert_eq!(row["status"], "configured");

    let tested = call("mcp.servers.test", json!({"name":"fixture"})).await.unwrap();
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["tools"], json!([]));
    assert!(tested["error"].as_str().is_some_and(|error| error.contains("portable-fixture")), "{tested}");
}

#[tokio::test]
async fn catalog_and_named_server_management_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    // Sealing at rest is pinned by the engine tests (the marker only counts
    // in that crate's own test build); here we pin no-echo and round-trip.
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    assert_eq!(call("mcp.catalog", json!({})).await.unwrap(), json!({"servers": []}));
    assert_eq!(shared.dispatch("mcp.catalog", &json!({}), &peer(false)).await.unwrap(), json!({"servers": []}));

    let url = fixture_mcp_server().await;
    // Stdio is deferred explicitly: a command over RPC needs a trust design.
    let stdio = call("mcp.servers.add", json!({"name":"shell","config":{"command":"npx","args":["-y","x"]}})).await.unwrap_err();
    assert_eq!(stdio.code, 4063);
    assert!(stdio.message.contains("deferred"), "{}", stdio.message);
    // The catalog is empty, so a preset alone resolves nothing.
    let preset = call("mcp.servers.add", json!({"name":"fs","preset":"filesystem"})).await.unwrap_err();
    assert_eq!(preset.code, 4063);
    assert!(preset.message.contains("preset"), "{}", preset.message);
    // Writes need the private profile client.
    let outsider = call_outsider(shared).await;
    assert_eq!(outsider.code, 4403);

    let added = call("mcp.servers.add", json!({"name":"files","config":{"url":url},"bearer_token":"fixture-secret"})).await.unwrap();
    assert_eq!(added["ok"], true);
    assert_eq!(added["name"], "files");
    assert_eq!(added["server"]["transport"], "http");
    assert_eq!(added["server"]["url"], url);
    assert_eq!(added["server"]["auth"], "bearer");
    assert_eq!(added["server"]["source"], "config");
    assert!(!added.to_string().contains("fixture-secret"), "{added}");
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    let files = stored.iter().find(|server| server.name == "files").expect("stored files row");
    assert!(files.has_token());
    assert_eq!(mercury_engine::secret::unseal(files.token.as_deref().unwrap()).unwrap(), "fixture-secret");

    let duplicate = call("mcp.servers.add", json!({"name":"files","config":{"url":url}})).await.unwrap_err();
    assert_eq!(duplicate.code, 4090);

    let listed = call("mcp.servers.list", json!({})).await.unwrap();
    let row = listed["servers"].as_array().unwrap().iter().find(|row| row["name"] == "files").expect("files row");
    assert_eq!(row["auth"], "bearer");
    assert_eq!(row["enabled"], true);
    assert!(!listed.to_string().contains("fixture-secret"), "{listed}");
    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let row = status["servers"].as_array().unwrap().iter().find(|row| row["name"] == "files").expect("files status row");
    assert_eq!(row["source"], "config");
    assert_eq!(row["status"], "configured");
    assert_eq!(row["disabled"], false);
    assert!(!status.to_string().contains("fixture-secret"), "{status}");

    let tested = call("mcp.servers.test", json!({"name":"files"})).await.unwrap();
    assert_eq!(tested["ok"], true, "{tested}");
    assert!(tested["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "read_file"));

    let keyed = call("mcp.servers.set_api_key", json!({"name":"files","value":"Bearer rotated-secret"})).await.unwrap();
    assert_eq!(keyed["env_var"], "MCP_FILES_API_KEY");
    assert_eq!(keyed["server"]["auth"], "bearer");
    assert!(!keyed.to_string().contains("rotated-secret"), "{keyed}");
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    let files = stored.iter().find(|server| server.name == "files").expect("stored files row");
    assert_eq!(mercury_engine::secret::unseal(files.token.as_deref().unwrap()).unwrap(), "rotated-secret");
    assert!(call("mcp.servers.set_api_key", json!({"name":"files","value":"Bearer"})).await.is_err());
    assert_eq!(call("mcp.servers.set_api_key", json!({"name":"ghost","value":"x"})).await.unwrap_err().code, 4064);
    assert_eq!(call("mcp.servers.test", json!({"name":"files"})).await.unwrap()["ok"], true);

    // A profile-wide disable refuses the probe without presenting the token.
    let changes = json!({"mcp_tools": false});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let refused = call("mcp.servers.test", json!({"name":"files"})).await.unwrap();
    assert_eq!(refused["ok"], false);
    assert!(refused["error"].as_str().is_some_and(|error| error.contains("disabled")), "{refused}");
    let changes = json!({"mcp_tools": true});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();

    let removed = call("mcp.servers.remove", json!({"name":"files"})).await.unwrap();
    assert_eq!(removed, json!({"ok": true, "removed": true}));
    assert_eq!(call("mcp.servers.test", json!({"name":"files"})).await.unwrap_err().code, 4064);
    assert_eq!(call("mcp.servers.remove", json!({"name":"files"})).await.unwrap_err().code, 4064);
    let listed = call("mcp.servers.list", json!({})).await.unwrap();
    assert!(listed["servers"].as_array().unwrap().iter().all(|row| row["name"] != "files"));
}

async fn call_outsider(shared: &Arc<Shared>) -> RpcError {
    shared
        .dispatch("mcp.servers.add", &json!({"name":"files","config":{"url":"http://127.0.0.1:9/mcp"}}), &peer(false))
        .await
        .unwrap_err()
}

#[tokio::test]
async fn legacy_default_rows_survive_beside_named_servers() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();
    call("mcp.servers.add", json!({"name":"extra","config":{"url":"http://127.0.0.1:9/mcp"}})).await.unwrap();

    let listed = call("mcp.servers.list", json!({})).await.unwrap();
    let rows = listed["servers"].as_array().unwrap();
    assert_eq!(rows[0]["name"], "mcp");
    assert_eq!(rows[0]["source"], "profile");
    assert_eq!(rows[0]["url"], url);
    assert_eq!(rows[1]["name"], "extra");
    assert_eq!(rows[1]["source"], "config");

    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let rows = status["servers"].as_array().unwrap();
    assert_eq!(rows[0]["name"], "mcp");
    assert_eq!(rows[0]["source"], "profile");
    assert_eq!(rows[0]["status"], "configured");
    assert_eq!(rows[1]["name"], "extra");
    assert_eq!(rows[1]["status"], "configured");

    assert_eq!(call("mcp.servers.test", json!({"name":"mcp"})).await.unwrap()["ok"], true);
}
