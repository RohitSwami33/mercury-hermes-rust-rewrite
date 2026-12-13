use super::*;
use std::path::Path;

fn plugin_fixture(root: &Path, entry: &plugins::CatalogEntry, sha: &str, enabled: bool, manifest: &str) {
    let checkout = root.join("plugins").join(&entry.name);
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("plugin.json"), manifest).unwrap();
    let mut pin_entry = entry.clone();
    pin_entry.sha = sha.to_owned();
    let pin = plugins::PluginSource::from_catalog(&pin_entry).unwrap();
    let record = plugins::Installed {
        name: entry.name.clone(),
        title: entry.name.clone(),
        version: "1.0.0".into(),
        sha: sha.into(),
        enabled,
        skills: vec!["first".into()],
        provenance: Some(plugins::PluginProvenance::capture(pin, &checkout, &[], None).unwrap()),
        ..Default::default()
    };
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    std::fs::write(
        root.join("plugins/installed.json"),
        serde_json::to_vec(&vec![record]).unwrap(),
    )
    .unwrap();
    mercury_engine::skill_catalog::put_documents(
        root,
        &format!("plugin/{}/", entry.name),
        vec![(format!("plugin/{}/first", entry.name), "first document".into())],
    )
    .unwrap();
}

fn example_entry() -> plugins::CatalogEntry {
    plugins::CatalogEntry {
        name: "example".into(),
        title: "Example".into(),
        repo: "https://example.test/fixtures/plugins".into(),
        sha: "f".repeat(40),
        subdir: String::new(),
    }
}

async fn start_gateway(dir: &tempfile::TempDir) -> (RunningGateway, PathBuf) {
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_owned();
    (gateway, root)
}

#[tokio::test]
async fn plugins_manage_lists_toggles_and_refuses_nonowners() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    plugin_fixture(&root, &example_entry(), &"f".repeat(40), true, r#"{"name":"example"}"#);
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let listed = call("plugins.manage", json!({})).await.unwrap();
    assert_eq!(listed["user_count"], 1);
    assert_eq!(listed["plugins"][0]["name"], "example");
    assert_eq!(listed["plugins"][0]["key"], "example");
    assert_eq!(listed["plugins"][0]["version"], "1.0.0");
    assert_eq!(listed["plugins"][0]["status"], "enabled");

    let toggled = call("plugins.manage", json!({"action":"toggle","key":"example","enable":false})).await.unwrap();
    assert_eq!(toggled["ok"], true);
    assert_eq!(toggled["unchanged"], false);
    assert_eq!(toggled["enabled"], false);
    assert_eq!(toggled["restart_required"], false);
    assert_eq!(toggled["plugin"]["status"], "disabled");
    assert!(!plugins::installed(&root).unwrap()[0].enabled);

    let again = call("plugins.manage", json!({"action":"toggle","name":"example","enable":false})).await.unwrap();
    assert_eq!(again["unchanged"], true);

    let back = call("plugins.manage", json!({"action":"toggle","key":"example","enable":true})).await.unwrap();
    assert_eq!(back["enabled"], true);
    assert!(plugins::installed(&root).unwrap()[0].enabled);

    let missing_enable = call("plugins.manage", json!({"action":"toggle","key":"example"})).await.unwrap_err();
    assert!(missing_enable.message.contains("enable is required"), "{}", missing_enable.message);
    let missing_plugin = call("plugins.manage", json!({"action":"toggle","key":"ghost","enable":true})).await.unwrap_err();
    assert!(missing_plugin.message.contains("not installed"), "{}", missing_plugin.message);
    let unknown_action = call("plugins.manage", json!({"action":"explode"})).await.unwrap_err();
    assert!(unknown_action.message.contains("Unknown plugins.manage action"), "{}", unknown_action.message);
    let unknown_param = call("plugins.manage", json!({"action":"list","bogus":1})).await.unwrap_err();
    assert!(unknown_param.message.contains("Unknown plugins.manage parameter"), "{}", unknown_param.message);

    let other = peer(false);
    let denied = gateway.shared.dispatch("plugins.manage", &json!({"action":"toggle","key":"example","enable":false}), &other).await.unwrap_err();
    assert_eq!(denied.code, 4403);
    assert!(plugins::installed(&root).unwrap()[0].enabled, "a refused toggle changes nothing");
    let read = gateway.shared.dispatch("plugins.manage", &json!({"action":"list"}), &other).await.unwrap();
    assert_eq!(read["plugins"][0]["name"], "example");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_manage_removes_and_clears_memory_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    plugin_fixture(&root, &example_entry(), &"f".repeat(40), true, r#"{"name":"example"}"#);
    ProfileSettings::transact(&root, |settings| {
        let mut next = settings.clone();
        next.memory_provider = mercury_engine::settings::MemoryProvider::Plugin("example".into());
        Ok(next)
    })
    .unwrap();
    let local = peer(true);

    let removed = gateway.shared.dispatch(
        "plugins.manage",
        &json!({"action":"remove","name":"example"}),
        &local,
    )
    .await
    .unwrap();
    assert_eq!(removed["ok"], true);
    assert_eq!(removed["name"], "example");
    assert_eq!(removed["cleared_memory_provider"], true);
    assert!(plugins::installed(&root).unwrap().is_empty());

    let again = gateway.shared.dispatch(
        "plugins.manage",
        &json!({"action":"remove","name":"example"}),
        &local,
    )
    .await
    .unwrap_err();
    assert!(again.message.contains("not installed"), "{}", again.message);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_manage_settings_writes_non_secret_only() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let extensions_key = format!("com.nousresearch.{}", ["her", "mes"].concat());
    let manifest = serde_json::json!({
        "name": "example",
        "extensions": {extensions_key: {"config_schema": {
            "greeting": {"type": "str", "description": "Greeting"},
            "api_token": {"type": "str", "description": "Token"},
        }}},
    })
    .to_string();
    plugin_fixture(&root, &example_entry(), &"f".repeat(40), true, &manifest);
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("plugins.manage", &params, &local).await;

    let listed = call(json!({"action":"list"})).await.unwrap();
    let schema = listed["plugins"][0]["settings_schema"].as_array().unwrap();
    let by_key = |key: &str| schema.iter().find(|field| field["key"] == key).unwrap();
    assert_eq!(by_key("greeting")["type"], "string");
    assert_eq!(by_key("api_token")["has_value"], false);

    let saved = call(json!({"action":"settings","key":"example","values":{"greeting":"hello"}})).await.unwrap();
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["written"], json!(["greeting"]));
    assert_eq!(plugins::config(&root, "example")["greeting"], json!("hello"));

    let secret = call(json!({"action":"settings","key":"example","values":{"api_token":"x"}})).await.unwrap_err();
    assert!(secret.message.contains("secret"), "{}", secret.message);
    let no_values = call(json!({"action":"settings","key":"example"})).await.unwrap_err();
    assert!(no_values.message.contains("values must be an object"), "{}", no_values.message);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_manage_refusals_and_update_states() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("plugins.manage", &params, &local).await;

    for (params, needle) in [
        (json!({"action":"install_desktop","catalog_name":"example","ref":"abc"}), "Desktop-half"),
        (json!({"action":"remove_desktop","name":"example"}), "desktop half"),
        (json!({"action":"onboarding"}), "onboarding"),
        (json!({"action":"presence","names":["example"]}), "presence"),
        (json!({"action":"auto_update","enable":true}), "Automatic plugin updates"),
        (json!({"action":"install","identifier":"owner/repo"}), "Custom-source"),
        (json!({"action":"inspect","catalog_name":"no-such-plugin-xyz"}), "No catalog plugin"),
        (json!({"action":"install","catalog_name":"no-such-plugin-xyz"}), "No catalog plugin"),
    ] {
        let refused = call(params).await.unwrap();
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(refused["error"].as_str().unwrap().contains(needle), "{refused}");
    }
    let no_source = call(json!({"action":"install"})).await.unwrap_err();
    assert!(no_source.message.contains("catalog_name is required"), "{}", no_source.message);

    // A bundled catalog pin already installed at its pin reports unchanged;
    // the same plugin recorded at another commit refuses the moved pin.
    let bundled = plugins::updates::catalog(&root);
    let entry = bundled.first().expect("the bundled catalog offers a plugin").entry.clone();
    let manifest = format!(r#"{{"name":"{}"}}"#, entry.name);
    plugin_fixture(&root, &entry, &entry.sha.clone(), true, &manifest);
    let unchanged = call(json!({"action":"update","name":entry.name})).await.unwrap();
    assert_eq!(unchanged["ok"], true);
    assert_eq!(unchanged["unchanged"], true);
    assert_eq!(unchanged["sha"], entry.sha);

    plugin_fixture(&root, &entry, &"0".repeat(40), true, &manifest);
    let moved = call(json!({"action":"update","name":entry.name})).await.unwrap();
    assert_eq!(moved["ok"], false);
    assert!(moved["error"].as_str().unwrap().contains("capability-delta"), "{moved}");

    plugin_fixture(&root, &entry, &entry.sha.clone(), true, &manifest);
    let all = call(json!({"action":"update_all"})).await.unwrap();
    assert_eq!(all["ok"], true);
    assert_eq!(all["current"], 1);
    assert_eq!(all["results"], json!([]));
    assert_eq!(all["skipped"], json!([]));

    gateway.shutdown().await.unwrap();
}
