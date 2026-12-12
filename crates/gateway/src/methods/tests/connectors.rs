use super::*;
use axum::{Json, Router, response::IntoResponse, routing::post};

async fn start_gateway(dir: &std::path::Path) -> RunningGateway {
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    Gateway::start(GatewayConfig::new(dir, config)).await.unwrap()
}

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

#[tokio::test]
async fn empty_profile_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // The private client sees the MCP kind and the native Telegram kind;
    // nothing is configured yet.
    let catalog = call("connectors.catalog", json!({})).await.unwrap();
    let slugs: Vec<&str> = catalog["connectors"].as_array().unwrap()
        .iter().filter_map(|row| row["slug"].as_str()).collect();
    assert_eq!(slugs, ["mcp", "telegram"], "{catalog}");
    assert_eq!(catalog["connectors"][0]["category"], "mcp");
    assert_eq!(catalog["connectors"][0]["logo_url"], Value::Null);

    let listed = call("connectors.list", json!({})).await.unwrap();
    assert_eq!(listed, json!({"available": true, "connectors": []}));

    let tools = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap_err();
    assert_eq!(tools.code, 4064, "{tools:?}");

    // Engine defaults apply (mcp_tools on, no filter): unrestricted.
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "unrestricted", "{policy}");
    assert_eq!(policy["effective"]["version"], 1);
    assert!(!policy["effective"]["revision"].as_str().unwrap().is_empty());
    assert!(policy["effective"]["issued_at_ms"].as_i64().is_some_and(|at| at > 0));
    assert_eq!(policy["layers"].as_array().unwrap().len(), 1);
    assert_eq!(policy["layers"][0]["kind"], "member");
    assert_eq!(policy["layers"][0]["body"]["mode"], "unrestricted");
    assert_eq!(policy["layers"][0]["revision"], policy["effective"]["revision"]);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn configured_mcp_row_hides_the_token_and_policy_follows_the_filter() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1234/mcp", "fixture-token-secret", false).unwrap();
    let listed = call("connectors.list", json!({})).await.unwrap();
    assert!(
        !listed.to_string().contains("fixture-token-secret"),
        "the token must never echo: {listed}"
    );
    let rows = listed["connectors"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed}");
    let row = &rows[0];
    assert_eq!(row["connector"], "mcp");
    assert_eq!(row["enabled"], true);
    assert_eq!(row["connected"], false);
    assert_eq!(row["connection_status"], "configured");
    assert_eq!(row["has_token"], true);
    assert_eq!(row["url"], "http://127.0.0.1:1234/mcp");
    assert_eq!(row["gateway_disabled_tools"], json!([]));

    // An exclude filter is the deny policy the engine applies.
    let url = "http://127.0.0.1:1234/mcp";
    let changes = json!({"mcp_server_settings": {url: {"tools": {"exclude": ["write_file"]}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let row = &call("connectors.list", json!({})).await.unwrap()["connectors"][0];
    assert_eq!(row["gateway_disabled_tools"], json!(["write_file"]));
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "deny", "{policy}");
    assert_eq!(policy["effective"]["tools"]["mcp"], json!(["write_file"]));
    assert_eq!(policy["effective"]["tags"]["disable"], json!(["write_file"]));
    assert_eq!(policy["layers"][0]["body"]["mode"], "deny");

    // An include filter wins over exclude, as in the engine.
    let changes = json!({"mcp_server_settings": {url: {"tools": {"include": ["read_file"], "exclude": ["read_file"]}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "allow", "{policy}");
    assert_eq!(policy["effective"]["tools"]["mcp"], json!(["read_file"]));
    assert_eq!(policy["effective"]["connectors"], json!(["mcp"]));

    // The master switch off is deny-all, and a disabled connector exposes
    // no tools without being probed.
    let changes = json!({"mcp_tools": false});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "deny-all", "{policy}");
    let row = &call("connectors.list", json!({})).await.unwrap()["connectors"][0];
    assert_eq!(row["enabled"], false);
    assert_eq!(row["connection_status"], "disabled");
    let tools = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap();
    assert_eq!(tools["tools"], json!([]));
    assert_eq!(tools["stale"], true);
    assert_eq!(tools["source"], "cache");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn tools_probe_the_configured_mcp_server() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();
    for params in [json!({"slug": "mcp"}), json!({"slug": "mcp", "refresh": true})] {
        let listed = call("connectors.tools", params).await.unwrap();
        assert_eq!(listed["connector"], "mcp", "{listed}");
        assert_eq!(listed["source"], "network");
        assert_eq!(listed["stale"], false);
        assert!(listed["fetched_at"].as_f64().is_some_and(|at| at > 0.0));
        let tools = listed["tools"].as_array().unwrap();
        let read = tools.iter().find(|tool| tool["name"] == "read_file").expect("read_file listed");
        assert_eq!(read["slug"], "mcp");
        assert_eq!(read["description"], "Read a file");
        assert_eq!(read["facet"], "unclassified");
        assert_eq!(read["no_auth"], true);
        assert_eq!(read["deprecated"], false);
        assert!(tools.iter().any(|tool| tool["name"] == "write_file"));
    }

    let unknown = call("connectors.tools", json!({"slug": "no_such_connector"})).await.unwrap_err();
    assert_eq!(unknown.code, 4064, "{unknown:?}");
    // Telegram is a catalog kind but holds no configuration here.
    let telegram = call("connectors.tools", json!({"slug": "telegram"})).await.unwrap_err();
    assert_eq!(telegram.code, 4064, "{telegram:?}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn telegram_row_reports_saved_state_without_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let token_text = "123456:abcdefghijklmnopqrstuvwxyz1234567890";
    mercury_telegram::Store::new(dir.path())
        .save_settings(&mercury_telegram::Settings {
            version: 1,
            token: Some(mercury_telegram::Token::parse(token_text).unwrap()),
            allowed: std::collections::BTreeSet::from([42]),
            bot: Some(mercury_telegram::Identity {
                id: 777,
                username: "fixture_bot".into(),
                name: "Fixture Bot".into(),
            }),
            enabled: false,
            agent_replies: true,
            cpa_operators: Default::default(),
        })
        .unwrap();

    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let listed = shared.dispatch("connectors.list", &json!({}), &local).await.unwrap();
    assert!(
        !listed.to_string().contains(token_text),
        "the bot token must never echo: {listed}"
    );
    let rows = listed["connectors"].as_array().unwrap();
    let row = rows.iter().find(|row| row["connector"] == "telegram").expect("telegram row");
    assert_eq!(row["enabled"], false);
    assert_eq!(row["connected"], false);
    assert_eq!(row["connection_status"], "inactive");
    assert_eq!(row["has_token"], true);
    assert_eq!(row["agent_replies"], true);
    assert_eq!(row["bot"]["id"], 777);
    assert_eq!(row["bot"]["username"], "fixture_bot");

    // A configured chat connector exposes no tools.
    let tools = shared
        .dispatch("connectors.tools", &json!({"slug": "telegram"}), &local)
        .await
        .unwrap();
    assert_eq!(tools["connector"], "telegram");
    assert_eq!(tools["tools"], json!([]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn malformed_params_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    for (method, params) in [
        ("connectors.catalog", json!({"bogus": 1})),
        ("connectors.catalog", json!({"profile": 42})),
        ("connectors.list", json!({"owner": {"type": "session", "session_id": "s"}})),
        ("connectors.list", json!({"owner": "account"})),
        ("connectors.list", json!({"owner": {"type": "account", "extra": 1}})),
        ("connectors.list", json!({"profile": 42})),
        ("connectors.tools", json!({})),
        ("connectors.tools", json!({"slug": ""})),
        ("connectors.tools", json!({"slug": 42})),
        ("connectors.tools", json!({"slug": "mcp", "refresh": "yes"})),
        ("connectors.tools", json!({"slug": "mcp", "bogus": 1})),
        ("connectors.policy.get", json!({"bogus": 1})),
        ("connectors.policy.get", json!("nope")),
    ] {
        let refused = call(method, params.clone()).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{method} {params}: {refused:?}");
    }
    // The account owner shape is the one profile-scope owner accepted
    // (it then reads as the empty profile).
    let listed = call("connectors.list", json!({"owner": {"type": "account"}})).await.unwrap();
    assert_eq!(listed["connectors"], json!([]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn member_discovery_matches_the_profile_classification() {
    use reliquary_governance::{
        Assignment, HostAction, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId,
    };
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let mut config = GatewayConfig::new(
        home.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        },
    );
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let identity = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "connector-member-fixture".into(),
    };
    let catalog = shared
        .auth
        .teams
        .initialize(
            &identity.issuer,
            reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture"),
        )
        .unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::general_scope(catalog.profile());
    let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::AddMember {
                        member: assignment.member,
                        source: MembershipSource::Teams,
                        identity: identity.policy_binding(),
                    },
                    PolicyChange::CreateRole {
                        role: assignment.role,
                        definition: RoleDefinition {
                            name: "Connectors".into(),
                            tier: 0,
                            permissions: [
                                Permission::Access,
                                Permission::Host(HostAction::new("mercury.view_connector_state").unwrap()),
                            ].into(),
                            scopes: [scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(assignment),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let member = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
        member: Some(actor),
        principal: None,
        allow_unattached: false,
    };
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &member).await;

    // Profile classification plus the grant makes every read discoverable.
    let discovered = call("rpc.discover", json!({})).await.unwrap();
    let methods = discovered["methods"].as_array().unwrap();
    for method in ["connectors.catalog", "connectors.list", "connectors.tools", "connectors.policy.get"] {
        assert!(
            methods.iter().any(|listed| listed == method),
            "{method} not discovered: {discovered}"
        );
    }

    // The private substrates stay private: no Telegram or messaging rows.
    let catalog = call("connectors.catalog", json!({})).await.unwrap();
    let slugs: Vec<&str> = catalog["connectors"].as_array().unwrap()
        .iter().filter_map(|row| row["slug"].as_str()).collect();
    assert_eq!(slugs, ["mcp"], "{catalog}");
    let listed = call("connectors.list", json!({})).await.unwrap();
    assert_eq!(listed, json!({"available": true, "connectors": []}));
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "unrestricted", "{policy}");

    // Probing presents the stored credential, so it stays private even
    // for a granted member once the endpoint is configured.
    mercury_engine::connector::save(home.path(), "http://127.0.0.1:1234/mcp", "", false).unwrap();
    let listed = call("connectors.list", json!({})).await.unwrap();
    assert_eq!(listed["connectors"][0]["connector"], "mcp");
    let probed = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap_err();
    assert_eq!(probed.code, 4403, "{probed:?}");
    gateway.shutdown().await.unwrap();
}
