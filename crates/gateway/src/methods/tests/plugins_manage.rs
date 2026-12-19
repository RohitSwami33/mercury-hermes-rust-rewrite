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

fn seed_sibling(root: &Path, template: &str) {
    let mut manifest: Value = serde_json::from_str(template).unwrap();
    manifest["name"] = json!("sibling");
    let mut records = plugins::installed(root).unwrap();
    let sibling = plugins::CatalogEntry { name: "sibling".into(), ..example_entry() };
    plugin_fixture(root, &sibling, &"e".repeat(40), true, &manifest.to_string());
    records.extend(plugins::installed(root).unwrap());
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&records).unwrap()).unwrap();
    plugins::merge_config(root, "sibling", json!({"greeting":"keep me"}).as_object().unwrap(), None).unwrap();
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
async fn mobile_skill_provenance_matches_each_installed_source() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    plugin_fixture(&root, &example_entry(), &"f".repeat(40), true, r#"{"name":"example"}"#);
    mercury_engine::skill_catalog::put_documents(
        &root, "custom/", vec![("custom/demo".into(), "Profile document".into())],
    ).unwrap();
    let rows: Value = reqwest::Client::new()
        .get(format!("{}/api/skills", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let builtin = mercury_engine::skill_catalog::entries().iter()
        .find(|entry| entry.id.ends_with("/apple/apple-notes")).unwrap();
    for (id, expected) in [
        (builtin.id.as_str(), "bundled"),
        ("custom/demo", "agent"),
        ("plugin/example/first", "external"),
    ] {
        let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id)
            .unwrap_or_else(|| panic!("Missing skill {id}"));
        assert_eq!(row["provenance"], expected, "{id}");
        assert_eq!(row["enabled"], true, "{id}");
        assert_eq!(row["usage"], 0, "{id}");
    }
    gateway.shutdown().await.unwrap();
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
    // A whitespace-padded write normalizes like the handler trims: the
    // remote canonical peer still hits the PRIVATE gate (4403, nothing
    // changes), while the local owner executes the padded toggle and a
    // padded read stays a read for the remote peer.
    let padded = gateway.shared.dispatch("plugins.manage", &json!({"action":" toggle ","key":"example","enable":false}), &other).await.unwrap_err();
    assert_eq!(padded.code, 4403, "{padded:?}");
    assert!(plugins::installed(&root).unwrap()[0].enabled, "a padded refused toggle changes nothing");
    let padded_read = gateway.shared.dispatch("plugins.manage", &json!({"action":" list "}), &other).await.unwrap();
    assert_eq!(padded_read["plugins"][0]["name"], "example");
    let padded_local = call("plugins.manage", json!({"action":" toggle ","key":"example","enable":false})).await.unwrap();
    assert_eq!(padded_local["enabled"], false);
    call("plugins.manage", json!({"action":"toggle","key":"example","enable":true})).await.unwrap();
    let read = gateway.shared.dispatch("plugins.manage", &json!({"action":"list"}), &other).await.unwrap();
    assert_eq!(read["plugins"][0]["name"], "example");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_manage_removes_and_clears_memory_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    plugin_fixture(&root, &example_entry(), &"f".repeat(40), true, r#"{"name":"example"}"#);
    ProfileSettings::update(
        &root,
        &serde_json::json!({"memory_provider": "plugin:example"})
            .as_object()
            .unwrap()
            .clone(),
    )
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
    // Engine uninstall only advances the memory-provider revision; the
    // saved selection still names the removed plugin, so the honest
    // report is false (the field reports effect, not intent).
    assert_eq!(removed["cleared_memory_provider"], false);
    assert_eq!(
        ProfileSettings::load(&root).unwrap().memory_provider,
        mercury_engine::settings::MemoryProvider::Plugin("example".into())
    );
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
    seed_sibling(&root, &manifest);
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
    assert_eq!(plugins::config(&root, "sibling")["greeting"], json!("keep me"));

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
    assert!(all["catalog_error"].is_null(), "{all}");
    assert!(all["checked_at"].is_null(), "{all}");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_manage_settings_preserve_secrets_and_refuse_unknown() {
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
    seed_sibling(&root, &manifest);
    // Seed a sealed secret plus a non-secret value through the engine
    // directly (the gateway verb itself refuses secret keys).
    let seed_values = json!({"api_token": "s3cr3t-value", "greeting": "hi"}).as_object().unwrap().clone();
    plugins::set_config(&root, "example", &seed_values, None).unwrap();
    assert_eq!(plugins::secret_states(&root, "example")["api_token"], plugins::SecretState::Saved);
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("plugins.manage", &params, &local).await;

    // A non-secret update must not wipe the sealed secret it did not
    // re-supply: still sealed-present afterwards, non-secret updated.
    let saved = call(json!({"action":"settings","key":"example","values":{"greeting":"hello"}})).await.unwrap();
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["written"], json!(["greeting"]));
    assert_eq!(plugins::secret_states(&root, "example")["api_token"], plugins::SecretState::Saved);
    assert_eq!(plugins::config(&root, "example")["api_token"], json!("s3cr3t-value"));
    assert_eq!(plugins::config(&root, "example")["greeting"], json!("hello"));
    assert_eq!(plugins::config(&root, "sibling")["greeting"], json!("keep me"));
    let listed = call(json!({"action":"list"})).await.unwrap();
    let schema = listed["plugins"][0]["settings_schema"].as_array().unwrap();
    let token = schema.iter().find(|field| field["key"] == "api_token").unwrap();
    assert_eq!(token["has_value"], true, "{token}");

    // Ghost plugins refuse (no installed record), unknown keys refuse,
    // and secret keys refuse trimmed and case-insensitively.
    let ghost = call(json!({"action":"settings","key":"ghost","values":{"greeting":"x"}})).await.unwrap_err();
    assert!(ghost.message.contains("not installed"), "{}", ghost.message);
    let unknown = call(json!({"action":"settings","key":"example","values":{"nope":"x"}})).await.unwrap_err();
    assert!(unknown.message.contains("Unknown setting"), "{}", unknown.message);
    for key in ["api_token", " API_TOKEN ", "Api_Token"] {
        let secret = call(json!({"action":"settings","key":"example","values":{key:"x"}})).await.unwrap_err();
        assert!(secret.message.contains("secret"), "{key}: {}", secret.message);
    }
    // Untouched by every refusal above.
    assert_eq!(plugins::secret_states(&root, "example")["api_token"], plugins::SecretState::Saved);
    assert_eq!(plugins::config(&root, "example")["greeting"], json!("hello"));
    assert_eq!(plugins::config(&root, "sibling")["greeting"], json!("keep me"));

    // Padded non-secret keys normalize (trim) like the action does.
    let padded = call(json!({"action":"settings","key":"example","values":{" greeting ":"again"}})).await.unwrap();
    assert_eq!(padded["written"], json!(["greeting"]));
    assert_eq!(plugins::config(&root, "example")["greeting"], json!("again"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_manage_consent_force_and_catalog_source_rules() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("plugins.manage", &params, &local).await;
    let entry = plugins::updates::catalog(&root).first().expect("bundled catalog").entry.clone();

    // catalog_name plus a custom source refuses instead of silently
    // installing the catalog entry.
    let both = call(json!({"action":"install","catalog_name":entry.name,"identifier":"owner/repo"})).await.unwrap();
    assert_eq!(both["ok"], false);
    assert!(both["error"].as_str().unwrap().contains("not both"), "{both}");

    // Present-but-false consent installs nothing; true consent without
    // the inspected pin installs nothing. Neither reaches the network.
    let declined = call(json!({"action":"install","catalog_name":entry.name,"accept_capabilities":false})).await.unwrap();
    assert_eq!(declined["ok"], false);
    assert!(declined["error"].as_str().unwrap().contains("accept_capabilities is false"), "{declined}");
    let pinless = call(json!({"action":"install","catalog_name":entry.name,"accept_capabilities":true})).await.unwrap();
    assert_eq!(pinless["ok"], false);
    assert!(pinless["error"].as_str().unwrap().contains("inspected pin"), "{pinless}");

    // Inspect type-checks both consent params before any fetch.
    for params in [
        json!({"action":"inspect","catalog_name":entry.name,"force":"yes"}),
        json!({"action":"inspect","catalog_name":entry.name,"accept_capabilities":1}),
    ] {
        assert!(call(params.clone()).await.is_err(), "{params} must refuse on param type");
    }

    // force:false refuses overwriting the existing same-source install,
    // again before any fetch of the catalog pin.
    let manifest = format!(r#"{{"name":"{}"}}"#, entry.name);
    plugin_fixture(&root, &entry, &entry.sha.clone(), true, &manifest);
    let forced = call(json!({"action":"install","catalog_name":entry.name,"force":false})).await.unwrap();
    assert_eq!(forced["ok"], false);
    assert!(forced["error"].as_str().unwrap().contains("already installed"), "{forced}");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_manage_update_all_skips_unchecked_pins_and_surfaces_catalog_error() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("plugins.manage", &params, &local).await;
    let entry = plugins::updates::catalog(&root).first().expect("bundled catalog").entry.clone();

    // A legacy record (no provenance) at a moved pin is not pending-
    // eligible: update_all must skip it, never install over it directly.
    let checkout = root.join("plugins").join(&entry.name);
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("plugin.json"), format!(r#"{{"name":"{}"}}"#, entry.name)).unwrap();
    let record = plugins::Installed {
        name: entry.name.clone(),
        title: entry.name.clone(),
        version: "1.0.0".into(),
        sha: "0".repeat(40),
        enabled: true,
        ..Default::default()
    };
    std::fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&vec![record]).unwrap()).unwrap();
    let skipped = call(json!({"action":"update_all"})).await.unwrap();
    assert_eq!(skipped["ok"], true, "{skipped}");
    assert_eq!(skipped["current"], 0);
    assert_eq!(skipped["results"], json!([]));
    assert_eq!(skipped["skipped"][0]["name"], entry.name);
    assert!(skipped["skipped"][0]["reason"].as_str().unwrap().contains("Not eligible"), "{skipped}");

    // A recorded catalog refresh failure surfaces as ok:false with the
    // error and check time, applying nothing.
    plugins::updates::save_status(&root, &plugins::updates::Status {
        checked_at: Some(1_700_000_000),
        catalog_error: Some("Catalog refresh failed".into()),
        ..Default::default()
    })
    .unwrap();
    let failed = call(json!({"action":"update_all"})).await.unwrap();
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["catalog_error"], "Catalog refresh failed");
    assert_eq!(failed["checked_at"], 1_700_000_000);
    assert_eq!(failed["results"], json!([]));

    gateway.shutdown().await.unwrap();
}
