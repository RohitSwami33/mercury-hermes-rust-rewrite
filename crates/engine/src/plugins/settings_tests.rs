use super::*;

#[test]
fn plugin_config_validates_schema_types_rejects_malformed_and_handles_secrets() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(".sealed-in-tests"), "").unwrap();
    let package = dir(root.path()).join("kit");
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("plugin.json"),
        r#"{
            "name": "kit",
            "extensions": {
                "com.nousresearch.hermes": {
                    "config_schema": {
                        "api_key": { "type": "str", "secret": true },
                        "enabled": { "type": "bool" },
                        "retries": { "type": "int" },
                        "ratio": { "type": "float" },
                        "tags": { "type": "list" },
                        "headers": { "type": "dict" },
                        "label": { "type": "str" }
                    }
                }
            }
        }"#,
    )
    .unwrap();

    // 1. Valid form inputs save as their declared JSON types, and a blank secret is omitted.
    let mut form = BTreeMap::from([
        ("api_key".into(), "   ".into()),
        ("enabled".into(), "true".into()),
        ("retries".into(), "3".into()),
        ("ratio".into(), "0.75".into()),
        ("tags".into(), r#"["a", "b"]"#.into()),
        ("headers".into(), r#"{"x-env":"prod"}"#.into()),
        ("label".into(), "hello".into()),
    ]);
    let empty_clears = std::collections::BTreeSet::new();
    save_config_form(root.path(), "kit", &form, &empty_clears, None).unwrap();
    let saved = config(root.path(), "kit");
    assert!(!saved.contains_key("api_key"), "blank secret must not be persisted");
    assert_eq!(saved["enabled"], Value::Bool(true));
    assert_eq!(saved["retries"], serde_json::json!(3));
    assert_eq!(saved["ratio"], serde_json::json!(0.75));
    assert_eq!(saved["tags"], serde_json::json!(["a", "b"]));
    assert_eq!(saved["headers"], serde_json::json!({"x-env": "prod"}));
    assert_eq!(saved["label"], serde_json::json!("hello"));
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Unset);

    // 2. Malformed list/dict/int/bool/float fail with a field error without touching disk.
    let before_bytes = fs::read(config_path(root.path(), "kit")).unwrap();
    for (field, bad) in [
        ("tags", "[1, 2"),
        ("tags", r#"{"not":"a list"}"#),
        ("headers", r#"["not", "a dict"]"#),
        ("headers", "{broken"),
        ("retries", "3.5"),
        ("enabled", "maybe"),
        ("ratio", "NaN"),
    ] {
        let mut broken = form.clone();
        broken.insert(field.into(), bad.into());
        let err = save_config_form(root.path(), "kit", &broken, &empty_clears, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains(field), "error should name {field}: {err}");
        assert_eq!(fs::read(config_path(root.path(), "kit")).unwrap(), before_bytes);
    }

    // 3. Pre-existing string values in config.json coerce cleanly to typed JSON when re-saved.
    fs::write(
        config_path(root.path(), "kit"),
        r#"{"enabled":"false","retries":"7","tags":"[\"legacy\"]","headers":"{\"k\":\"v\"}"}"#,
    )
    .unwrap();
    let legacy = config(root.path(), "kit");
    set_config(root.path(), "kit", &legacy, None).unwrap();
    let migrated = config(root.path(), "kit");
    assert_eq!(migrated["enabled"], Value::Bool(false));
    assert_eq!(migrated["retries"], serde_json::json!(7));
    assert_eq!(migrated["tags"], serde_json::json!(["legacy"]));
    assert_eq!(migrated["headers"], serde_json::json!({"k": "v"}));

    // 4. Saving a secret seals it; leaving it blank in a later form save preserves it;
    //    explicitly clearing removes it (even if unreadable).
    form.insert("api_key".into(), "super-secret".into());
    save_config_form(root.path(), "kit", &form, &empty_clears, None).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Saved);
    assert_eq!(config(root.path(), "kit")["api_key"], serde_json::json!("super-secret"));

    // Blank input without clear preserves the saved secret.
    form.insert("api_key".into(), String::new());
    form.insert("label".into(), "updated".into());
    save_config_form(root.path(), "kit", &form, &empty_clears, None).unwrap();
    assert_eq!(config(root.path(), "kit")["api_key"], serde_json::json!("super-secret"));
    assert_eq!(config(root.path(), "kit")["label"], serde_json::json!("updated"));

    // Deliberate clear removes the saved secret.
    let clears = std::collections::BTreeSet::from(["api_key".to_owned()]);
    save_config_form(root.path(), "kit", &form, &clears, None).unwrap();
    assert!(!saved_config(root.path(), "kit").contains_key("api_key"));
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Unset);

    // Unreadable secret is reported as Unreadable, preserved on normal save, and removed on deliberate clear.
    form.insert("api_key".into(), "another-secret".into());
    save_config_form(root.path(), "kit", &form, &empty_clears, None).unwrap();
    let raw = fs::read_to_string(config_path(root.path(), "kit")).unwrap();
    let damaged = raw.replace("mercury-sealed:1:", "mercury-sealed:1:AAAA");
    fs::write(config_path(root.path(), "kit"), &damaged).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Unreadable);
    form.insert("api_key".into(), String::new());
    save_config_form(root.path(), "kit", &form, &empty_clears, None).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Unreadable);
    save_config_form(root.path(), "kit", &form, &clears, None).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Unset);

    // 5. Legacy plaintext secrets are sealed when left blank in the form.
    fs::write(config_path(root.path(), "kit"), r#"{"api_key":"legacy-plaintext"}"#).unwrap();
    form.insert("api_key".into(), String::new());
    save_config_form(root.path(), "kit", &form, &empty_clears, None).unwrap();
    let upgraded = saved_config(root.path(), "kit");
    assert!(crate::secret::is_sealed(upgraded["api_key"].as_str().unwrap()));
    assert_eq!(config(root.path(), "kit")["api_key"], Value::String("legacy-plaintext".into()));

    // Legacy blank secret entries report Unset accurately.
    fs::write(config_path(root.path(), "kit"), r#"{"api_key":"   "}"#).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Unset);
    fs::write(config_path(root.path(), "kit"), r#"{"api_key":"plaintext-key"}"#).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Saved);

    // 6. Direct set_config accepts Null for secrets, rejects wrong non-string JSON types,
    //    and removes a readable secret when omitted (unlike unreadable secrets).
    set_config(root.path(), "kit", serde_json::json!({"api_key": null, "label": "ok"}).as_object().unwrap(), None).unwrap();
    assert!(!saved_config(root.path(), "kit").contains_key("api_key"));

    for (field, wrong) in [
        ("enabled", serde_json::json!(1)),
        ("retries", serde_json::json!(true)),
        ("ratio", serde_json::json!(false)),
        ("tags", serde_json::json!({"a": 1})),
        ("headers", serde_json::json!([1, 2])),
        ("label", serde_json::json!(["not a string"])),
    ] {
        let mut map = serde_json::Map::new();
        map.insert(field.into(), wrong);
        let before_wrong = fs::read(config_path(root.path(), "kit")).unwrap();
        let err = set_config(root.path(), "kit", &map, None).unwrap_err().to_string();
        assert!(err.contains(field), "expected {field} in type error: {err}");
        assert_eq!(fs::read(config_path(root.path(), "kit")).unwrap(), before_wrong);
    }

    // Readable sealed secret is removed by set_config when omitted (only unreadable ones are preserved).
    set_config(root.path(), "kit", serde_json::json!({"api_key": "readable-secret", "label": "a"}).as_object().unwrap(), None).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Saved);
    set_config(root.path(), "kit", serde_json::json!({"label": "b"}).as_object().unwrap(), None).unwrap();
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Unset);

    // 7. Changing config bumps memory_provider_revision; saving identical config (including
    //    re-submitting the same readable secret) reuses ciphertext and does not bump revision.
    let mut patch = serde_json::Map::new();
    patch.insert("memory_provider".into(), Value::String("plugin:kit".into()));
    let initial = crate::settings::ProfileSettings::update(root.path(), &patch).unwrap();
    assert_eq!(initial.memory_provider, crate::settings::MemoryProvider::Plugin("kit".into()));
    set_config(root.path(), "kit", serde_json::json!({"api_key": "same-secret", "label": "b"}).as_object().unwrap(), None).unwrap();
    let rev_after_first = crate::settings::ProfileSettings::load(root.path()).unwrap().memory_provider_revision;
    assert_eq!(rev_after_first, initial.memory_provider_revision + 1);
    let sealed_before = saved_config(root.path(), "kit")["api_key"].clone();
    // Re-submitting the identical secret keeps the ciphertext and revision unchanged.
    set_config(root.path(), "kit", serde_json::json!({"api_key": "same-secret", "label": "b"}).as_object().unwrap(), None).unwrap();
    assert_eq!(saved_config(root.path(), "kit")["api_key"], sealed_before);
    assert_eq!(crate::settings::ProfileSettings::load(root.path()).unwrap().memory_provider_revision, rev_after_first);
    // Changing the secret reseals with a new ciphertext and bumps memory_provider_revision.
    set_config(root.path(), "kit", serde_json::json!({"api_key": "rotated-secret", "label": "b"}).as_object().unwrap(), None).unwrap();
    assert_ne!(saved_config(root.path(), "kit")["api_key"], sealed_before);
    assert_eq!(crate::settings::ProfileSettings::load(root.path()).unwrap().memory_provider_revision, rev_after_first + 1);
    // Legacy plaintext migration changes storage representation, not the effective
    // credential. It must not invalidate an active memory-provider turn.
    let before_migration_revision =
        crate::settings::ProfileSettings::load(root.path()).unwrap().memory_provider_revision;
    fs::write(config_path(root.path(), "kit"), r#"{"api_key":"rotated-secret","label":"b"}"#).unwrap();
    set_config(root.path(), "kit", serde_json::json!({"api_key": "rotated-secret", "label": "b"}).as_object().unwrap(), None).unwrap();
    let upgraded = saved_config(root.path(), "kit");
    assert!(crate::secret::is_sealed(upgraded["api_key"].as_str().unwrap()));
    assert_eq!(
        crate::settings::ProfileSettings::load(root.path()).unwrap().memory_provider_revision,
        before_migration_revision,
        "re-entering the same legacy credential only migrates its representation",
    );

    // Leaving the same legacy credential blank in the form also upgrades it without
    // invalidating the selected memory provider.
    fs::write(config_path(root.path(), "kit"), r#"{"api_key":"rotated-secret","label":"b"}"#).unwrap();
    let migration_form = BTreeMap::from([
        ("api_key".to_owned(), String::new()),
        ("label".to_owned(), "b".to_owned()),
    ]);
    save_config_form(root.path(), "kit", &migration_form, &empty_clears, None).unwrap();
    assert!(crate::secret::is_sealed(saved_config(root.path(), "kit")["api_key"].as_str().unwrap()));
    assert_eq!(
        crate::settings::ProfileSettings::load(root.path()).unwrap().memory_provider_revision,
        before_migration_revision,
        "blank form save only migrates the stored representation",
    );

    // 8. merge_config patches non-secret values over the saved map and
    //    preserves secret entries untouched at the sealed level: a
    //    non-secret update must not wipe a readable sealed secret that
    //    was not re-supplied, and a supplied secret value is ignored.
    //    (Kept last: merges change effective config, unlike the
    //    representation-only migrations asserted above.)
    let sealed_before_merge = saved_config(root.path(), "kit")["api_key"].clone();
    merge_config(root.path(), "kit", serde_json::json!({"label": "merged"}).as_object().unwrap(), None).unwrap();
    assert_eq!(saved_config(root.path(), "kit")["api_key"], sealed_before_merge,
        "merge keeps the sealed secret ciphertext verbatim");
    assert_eq!(secret_states(root.path(), "kit")["api_key"], SecretState::Saved);
    assert_eq!(config(root.path(), "kit")["api_key"], Value::String("rotated-secret".into()));
    assert_eq!(config(root.path(), "kit")["label"], serde_json::json!("merged"));
    // An empty merge changes nothing, and a supplied secret is not applied.
    merge_config(root.path(), "kit", &serde_json::Map::new(), None).unwrap();
    assert_eq!(config(root.path(), "kit")["api_key"], Value::String("rotated-secret".into()));
    merge_config(root.path(), "kit", serde_json::json!({"api_key": "attacker-value", "label": "merged-2"}).as_object().unwrap(), None).unwrap();
    assert_eq!(saved_config(root.path(), "kit")["api_key"], sealed_before_merge,
        "merge ignores supplied secret values");
    assert_eq!(config(root.path(), "kit")["label"], serde_json::json!("merged-2"));
}

#[test]
fn clearing_legacy_blank_secret_invalidates_memory_when_default_exists() {
    let root = tempfile::tempdir().unwrap();
    let pkg = root.path().join("plugins/kit");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("__init__.py"), "").unwrap();
    fs::write(
        pkg.join("plugin.yaml"),
        "name: kit\nversion: 1.0.0\ndescription: Kit\n",
    )
    .unwrap();
    fs::write(
        pkg.join("plugin.json"),
        r#"{"name":"kit","extensions":{"com.nousresearch.hermes":{"config_schema":{"api_key":{"type":"str","secret":true,"default":"fallback-secret"},"label":{"type":"str"}}}}}"#,
    )
    .unwrap();
    save(
        root.path(),
        &[stamp_fixture(
            root.path(),
            Installed {
                name: "kit".into(),
                title: "Kit".into(),
                enabled: true,
                servers: vec!["python".into()],
                ..Default::default()
            },
        )],
    )
    .unwrap();
    let mut patch = serde_json::Map::new();
    patch.insert("memory_provider".into(), Value::String("plugin:kit".into()));
    crate::settings::ProfileSettings::update(root.path(), &patch).unwrap();

    for legacy_value in ["", "   "] {
        let cfg_path = config_path(root.path(), "kit");
        fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        fs::write(
            &cfg_path,
            serde_json::json!({ "api_key": legacy_value, "label": "a" }).to_string(),
        )
        .unwrap();
        let before = crate::settings::ProfileSettings::load(root.path())
            .unwrap()
            .memory_provider_revision;

        let form = BTreeMap::from([
            ("api_key".to_owned(), String::new()),
            ("label".to_owned(), "a".to_owned()),
        ]);
        let clears = std::collections::BTreeSet::from(["api_key".to_owned()]);
        save_config_form(root.path(), "kit", &form, &clears, None).unwrap();

        assert!(
            !saved_config(root.path(), "kit").contains_key("api_key"),
            "clearing legacy blank {legacy_value:?} removes the stored override"
        );
        let after = crate::settings::ProfileSettings::load(root.path())
            .unwrap()
            .memory_provider_revision;
        assert!(
            after > before,
            "clearing legacy stored {legacy_value:?} must advance memory_provider_revision (before={before}, after={after})"
        );
    }
}
