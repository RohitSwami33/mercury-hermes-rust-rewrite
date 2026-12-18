use super::*;

/// Boot config whose active provider label resolves as `openai`, with no
/// key saved yet, so `provider.get` starts unconfigured.
fn model_gateway_config(root: &Path) -> GatewayConfig {
    GatewayConfig::new(
        root,
        Config {
            base_url: "https://api.openai.com/v1".into(),
            model: "fixture-model".into(),
            api_key: String::new(),
            ..Default::default()
        },
    )
}

/// Enable sealing for this profile's credential store, as the engine
/// store tests do, so saved keys land encrypted rather than as text.
fn seal_marker(root: &Path) {
    fs::create_dir_all(root.join("providers")).unwrap();
    fs::write(root.join("providers/.sealed-in-tests"), []).unwrap();
}

fn saved_key(root: &Path, id: &str) -> String {
    let store = mercury_engine::credentials::EndpointStore::open(&root.join("providers")).unwrap();
    store.config(id).unwrap().api_key
}

#[tokio::test]
async fn model_catalog_announces_real_visible_key_changes_once() {
    use tokio::sync::broadcast::error::TryRecvError;

    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let store = mercury_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
    store.save(Some("catalog-go"), "Catalog Go", &Config {
        kind: mercury_engine::ProviderKind::OpenCodeGo,
        base_url: mercury_engine::OPENCODE_GO.into(),
        model: "kimi-k3".into(),
        api_key: "old-go-fixture".into(),
        ..Default::default()
    }).unwrap();
    store.save(Some("unlisted"), "Unlisted", &Config {
        base_url: "https://api.example.test/v1".into(),
        model: "fixture".into(),
        api_key: "old-unlisted-fixture".into(),
        ..Default::default()
    }).unwrap();
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    let mut changes = gateway.shared.catalog_changed.subscribe();
    for slug in ["current", "catalog-go", "unlisted"] {
        let visible = slug != "unlisted";
        let params = json!({"slug":slug,"api_key":"new-fixture"});
        gateway.shared.dispatch("model.save_key", &params, &local).await.unwrap();
        if visible { changes.try_recv().unwrap(); }
        assert!(matches!(changes.try_recv(), Err(TryRecvError::Empty)));

        gateway.shared.dispatch("model.save_key", &params, &local).await.unwrap();
        assert!(matches!(changes.try_recv(), Err(TryRecvError::Empty)));

        gateway.shared.dispatch("model.disconnect", &json!({"slug":slug}), &local).await.unwrap();
        if visible { changes.try_recv().unwrap(); }
        assert!(matches!(changes.try_recv(), Err(TryRecvError::Empty)));
        assert!(gateway.shared.dispatch("model.disconnect", &json!({"slug":slug}), &local).await.is_err());
        assert!(matches!(changes.try_recv(), Err(TryRecvError::Empty)));
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_key_mutations_refuse_a_concurrent_provider_switch() {
    for (method, key) in [
        ("model.save_key", Some("key-for-old-endpoint")),
        ("model.disconnect", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        seal_marker(dir.path());
        let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let change = json!({
            "base_url":"https://api.example.test/v1",
            "model":"new-model",
            "api_key":"key-for-new-endpoint"
        });
        let params = key.map_or_else(|| json!({"slug":"current"}), |key| {
            json!({"slug":"current","api_key":key})
        });
        let sessions = shared.sessions.lock().await;
        let mut set = Box::pin(shared.dispatch("provider.set", &change, &local));
        assert!(futures_util::poll!(set.as_mut()).is_pending());
        let mut rotate = Box::pin(shared.dispatch(method, &params, &local));
        assert!(futures_util::poll!(rotate.as_mut()).is_pending());
        drop(sessions);

        set.await.unwrap();
        let conflict = rotate.await.unwrap_err();
        assert_eq!(conflict.data["reason"], "provider_changed");
        assert_eq!(shared.provider().base_url, "https://api.example.test/v1");
        assert_eq!(shared.provider().model, "new-model");
        assert_eq!(saved_key(dir.path(), "active"), "key-for-new-endpoint");
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn pending_key_edit_refuses_a_change_of_authority_even_with_identical_values() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let mut config = model_gateway_config(dir.path());
    config.provider.api_key = "shared-fixture".into();
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let params = json!({"slug":"current"});
    let sessions = shared.sessions.lock().await;
    let mut disconnect = Box::pin(shared.dispatch("model.disconnect", &params, &local));
    assert!(futures_util::poll!(disconnect.as_mut()).is_pending());
    let before = lock(&shared.provider).clone();
    assert!(before.source == crate::provider::Source::Environment);
    shared.replace_provider(before.config, before.route, crate::provider::Source::Profile);
    drop(sessions);
    let error = disconnect.await.unwrap_err();
    assert_eq!(error.data["reason"], "provider_changed");
    assert!(shared.provider().api_key == "shared-fixture");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_rotation_keeps_a_stale_current_binding_fenced() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let created = shared.dispatch("session.create", &json!({"title":"Earlier provider"}), &local).await.unwrap();
    let sid = created["session_id"].as_str().unwrap();
    let live = shared.session(sid).await.unwrap();
    let previous = crate::provider_catalog::ModelEndpoint::new(None, &shared.provider()).unwrap();
    {
        let mut settings = lock(&live.settings);
        settings.model_endpoint = Some(previous.clone());
        settings.save(&live.dir).unwrap();
    }
    shared.dispatch("provider.set", &json!({
        "base_url":"https://api.example.test/v1","model":"new-model","api_key":"new-key"
    }), &local).await.unwrap();
    shared.dispatch("model.save_key", &json!({"slug":"current","api_key":"rotated-key"}), &local).await.unwrap();

    assert!(lock(&live.settings).model_endpoint.as_ref() == Some(&previous));
    assert!(previous.load(dir.path(), &shared.provider()).is_err());
    assert_ne!(lock(&live.config).api_key, "rotated-key");
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_save_key_then_provider_get_shows_configured_without_key_material() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    {
        let store =
            mercury_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
        let endpoint = Config {
            base_url: "https://example.test/v1".into(),
            model: "endpoint-model".into(),
            api_key: "endpoint-old-fixture".into(),
            ..Default::default()
        };
        store.save(Some("saved-endpoint"), "Saved Endpoint", &endpoint).unwrap();
    }
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false);

    let saved = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": "saved-current-fixture"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(saved["provider"]["slug"], "current");
    assert_eq!(saved["provider"]["is_current"], true);
    assert_eq!(saved["provider"]["authenticated"], true);
    assert!(!saved.to_string().contains("saved-current-fixture"), "save response carries key material");

    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], true);
    assert!(!shown.to_string().contains("saved-current-fixture"), "provider.get carries key material");
    assert!(saved_key(dir.path(), "active").trim() == "saved-current-fixture", "active key was not stored trimmed");

    // The stock registry id for the same host resolves to the same provider.
    let rotated = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "openai-api", "api_key": "rotated-current-fixture"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(rotated["provider"]["authenticated"], true);
    assert!(!rotated.to_string().contains("rotated-current-fixture"), "rotation response carries key material");
    assert!(saved_key(dir.path(), "active").trim() == "rotated-current-fixture", "active key was not rotated");

    let endpoint_saved = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "saved-endpoint", "api_key": "endpoint-new-fixture"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(endpoint_saved["provider"]["slug"], "saved-endpoint");
    assert_eq!(endpoint_saved["provider"]["name"], "Saved Endpoint");
    assert_eq!(endpoint_saved["provider"]["is_current"], false);
    assert_eq!(endpoint_saved["provider"]["authenticated"], true);
    assert!(!endpoint_saved.to_string().contains("endpoint-new-fixture"), "endpoint response carries key material");
    assert!(saved_key(dir.path(), "saved-endpoint").trim() == "endpoint-new-fixture", "endpoint key was not stored");

    // At-rest sealing is the engine store's contract (its own tests run
    // inside the app data directory and assert sealed envelopes); a
    // gateway test profile sits outside it, where the store keeps
    // owner-only files by design. What this layer must guarantee is that
    // no response above carried key material, checked per response.
    let document = fs::read_to_string(dir.path().join("providers/endpoints.json")).unwrap();
    assert!(document.contains("saved-endpoint"), "credential file lost the endpoint row");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_disconnect_clears_the_saved_key_and_refuses_a_second_clear() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": "disconnect-fixture"}),
            &local,
        )
        .await
        .unwrap();

    let cleared = gateway
        .shared
        .dispatch("model.disconnect", &json!({"slug": "current"}), &local)
        .await
        .unwrap();
    assert_eq!(cleared["slug"], "current");
    assert_eq!(cleared["disconnected"], true);
    assert!(!cleared.to_string().contains("disconnect-fixture"), "disconnect response carries key material");
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false);
    assert!(saved_key(dir.path(), "active").trim().is_empty(), "active key survived disconnect");

    // Stock parity: disconnecting again (or an unknown slug) finds nothing
    // to clear and is refused rather than silently succeeding.
    let again = gateway
        .shared
        .dispatch("model.disconnect", &json!({"slug": "current"}), &local)
        .await
        .unwrap_err();
    assert_eq!(again.code, 4005);
    let unknown = gateway
        .shared
        .dispatch("model.disconnect", &json!({"slug": "no-such-provider"}), &local)
        .await
        .unwrap_err();
    assert_eq!(unknown.code, 4005);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_key_verbs_refuse_malformed_params_without_echoing_supplied_values() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    let cases: Vec<Value> = vec![
        json!({}),
        json!({"slug": "current"}),
        json!({"api_key": "orphan-fixture"}),
        json!({"slug": "  ", "api_key": "blank-slug-fixture"}),
        json!({"slug": "current", "api_key": "   "}),
        json!({"slug": 7, "api_key": "typed-slug-fixture"}),
        json!({"slug": "current", "api_key": 7}),
        json!({"slug": "current", "api_key": "extra-param-fixture", "bogus": true}),
        json!({"slug": "current", "api_key": "zz\u{1}control-fixture"}),
        json!({"slug": "no-such-provider", "api_key": "unknown-slug-fixture"}),
        json!({"slug": "current", "api_key": "k".repeat(4097)}),
    ];
    for params in cases {
        let refused = gateway.shared.dispatch("model.save_key", &params, &local).await.unwrap_err();
        let wire = refused.value().to_string();
        for material in ["orphan-fixture", "blank-slug-fixture", "typed-slug-fixture", "extra-param-fixture", "unknown-slug-fixture", "zz-control"] {
            assert!(!wire.contains(material), "refusal echoes a supplied value");
        }
        assert!(!wire.contains(&"k".repeat(64)), "refusal echoes an oversized key");
    }
    let oversized = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": "k".repeat(4097)}), &local)
        .await
        .unwrap_err();
    assert_eq!(oversized.code, -32602);
    let unknown = gateway
        .shared
        .dispatch(
            "model.save_key",
            &json!({"slug": "no-such-provider", "api_key": "unknown-slug-fixture"}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(unknown.code, 4002);
    let missing = gateway
        .shared
        .dispatch("model.disconnect", &json!({}), &local)
        .await
        .unwrap_err();
    assert_ne!(missing.code, -32601);
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_key_normalization_trims_like_the_engine_credential_rules() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": " \t padded-fixture \n"}),
            &local,
        )
        .await
        .unwrap();
    assert!(saved_key(dir.path(), "active").trim() == "padded-fixture", "key was not trimmed before sealing");
    gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": "two words-fixture"}),
            &local,
        )
        .await
        .unwrap();
    assert!(saved_key(dir.path(), "active").trim() == "two words-fixture", "interior-space key changed");
    let control = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": "line\u{1}break-fixture"}),
            &local,
        )
        .await
        .unwrap_err();
    assert!(!control.value().to_string().contains("break-fixture"), "refusal echoes the supplied key");
    assert!(saved_key(dir.path(), "active").trim() == "two words-fixture", "refused key replaced the stored key");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_key_verbs_refuse_remote_and_member_peers() {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId,
    };
    for method in ["model.save_key", "model.disconnect"] {
        let classified = crate::teams::actions::classify(method, &json!({})).unwrap();
        assert_eq!(classified.target, crate::teams::actions::Target::ProviderAdministration);
        assert!(classified.actions.is_empty());
    }
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let mut config = model_gateway_config(dir.path());
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let remote = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: None,
        member: None,
        principal: None,
        allow_unattached: false,
    };
    for (method, params) in [
        ("model.save_key", json!({"slug": "current", "api_key": "remote-fixture"})),
        ("model.disconnect", json!({"slug": "current"})),
    ] {
        let refused = shared.dispatch(method, &params, &remote).await.unwrap_err();
        assert_eq!(refused.code, 4403);
        assert_eq!(refused.data["reason"], "permission_denied");
        assert!(!refused.value().to_string().contains("remote-fixture"), "refusal echoes a supplied value");
    }

    let identity = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "model-key-member-fixture".into(),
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
                            name: "Participate".into(),
                            tier: 0,
                            permissions: [Permission::Access].into(),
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
    for (method, params) in [
        ("model.save_key", json!({"slug": "current", "api_key": "member-fixture"})),
        ("model.disconnect", json!({"slug": "current"})),
    ] {
        let refused = shared.dispatch(method, &params, &member).await.unwrap_err();
        assert_eq!(refused.code, 4403);
        assert!(!refused.value().to_string().contains("member-fixture"), "refusal echoes a supplied value");
    }
    let shown = shared.dispatch("provider.get", &json!({}), &peer(true)).await.unwrap();
    assert_eq!(shown["has_key"], false);
    gateway.shutdown().await.unwrap();
}

/// Bind a live session to a saved endpoint the way a provider selection
/// does: endpoint scope minted from the endpoint config, in settings on
/// disk and in the session config.
fn bind_endpoint(session: &LiveSession, id: &str, config: &Config) {
    let endpoint =
        crate::provider_catalog::ModelEndpoint::new(Some(id.to_owned()), config).unwrap();
    {
        let mut settings = lock(&session.settings);
        settings.model_endpoint = Some(endpoint);
        settings.save(&session.dir).unwrap();
    }
    *lock(&session.config) = config.clone();
}

fn endpoint_config(api_key: &str) -> Config {
    Config {
        base_url: "https://example.test/v1".into(),
        model: "endpoint-model".into(),
        api_key: api_key.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn model_endpoint_bound_session_adopts_rotated_and_cleared_key() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    {
        let store =
            mercury_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
        store.save(Some("saved-endpoint"), "Saved Endpoint", &endpoint_config("endpoint-old-fixture")).unwrap();
    }
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    let summary = gateway.shared.library.create_session(None, None).unwrap();
    let session = gateway.shared.session(&summary.id).await.unwrap();
    bind_endpoint(&session, "saved-endpoint", &endpoint_config("endpoint-old-fixture"));

    // Rotation re-mints the bound session instead of fencing it: the idle
    // session config takes the new key and its endpoint scope loads it.
    let saved = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "saved-endpoint", "api_key": "endpoint-new-fixture"}), &local)
        .await
        .unwrap();
    assert_eq!(saved["provider"]["is_current"], false);
    assert_eq!(lock(&session.config).api_key, "endpoint-new-fixture");
    let endpoint = lock(&session.settings).model_endpoint.clone().unwrap();
    let loaded = endpoint.load(dir.path(), &gateway.shared.provider()).unwrap();
    assert_eq!(loaded.api_key, "endpoint-new-fixture");
    // The re-minted scope is persisted, so a reopened session adopts it too.
    let persisted = Settings::read(&session.dir).unwrap().model_endpoint.unwrap();
    assert!(persisted == endpoint);

    // Disconnect likewise: the session adopts the cleared credential and
    // its scope still loads (with an empty key) instead of bricking.
    gateway
        .shared
        .dispatch("model.disconnect", &json!({"slug": "saved-endpoint"}), &local)
        .await
        .unwrap();
    assert!(lock(&session.config).api_key.is_empty());
    let endpoint = lock(&session.settings).model_endpoint.clone().unwrap();
    let loaded = endpoint.load(dir.path(), &gateway.shared.provider()).unwrap();
    assert!(loaded.api_key.is_empty());

    drop(session);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_running_endpoint_session_applies_rotation_at_turn_end() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    {
        let store =
            mercury_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
        store.save(Some("saved-endpoint"), "Saved Endpoint", &endpoint_config("endpoint-old-fixture")).unwrap();
    }
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    let summary = gateway.shared.library.create_session(None, None).unwrap();
    let session = gateway.shared.session(&summary.id).await.unwrap();
    bind_endpoint(&session, "saved-endpoint", &endpoint_config("endpoint-old-fixture"));
    lock(&session.view).running = true;

    // Endpoint saves are not busy-gated: the rotation lands while the turn
    // runs, the running config is untouched, and the scope is re-minted.
    gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "saved-endpoint", "api_key": "endpoint-new-fixture"}), &local)
        .await
        .unwrap();
    assert_eq!(lock(&session.config).api_key, "endpoint-old-fixture", "running turn credential changed early");
    assert!(lock(&session.pending_rotation).is_some(), "rotation was not recorded as pending");
    let endpoint = lock(&session.settings).model_endpoint.clone().unwrap();
    assert_eq!(
        endpoint.load(dir.path(), &gateway.shared.provider()).unwrap().api_key,
        "endpoint-new-fixture"
    );

    // Turn end applies the pending rotation; the next admission then loads
    // the new key through the session endpoint.
    lock(&session.view).running = false;
    gateway.shared.apply_pending_rotation(&session);
    assert_eq!(lock(&session.config).api_key, "endpoint-new-fixture");
    assert!(lock(&session.pending_rotation).is_none());

    drop(session);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_slug_exact_endpoint_id_wins_over_active_label() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    {
        // An endpoint whose store id equals the active provider's label
        // (`openai` for the boot base URL): the exact id must win.
        let store =
            mercury_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
        let exact = Config {
            base_url: "https://api.openai.com/v1".into(),
            model: "exact-model".into(),
            api_key: "exact-old-fixture".into(),
            ..Default::default()
        };
        store.save(Some("openai"), "Exact OpenAI Endpoint", &exact).unwrap();
    }
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);

    let saved = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "openai", "api_key": "exact-new-fixture"}), &local)
        .await
        .unwrap();
    assert_eq!(saved["provider"]["is_current"], false);
    assert_eq!(saved["provider"]["name"], "Exact OpenAI Endpoint");
    assert!(saved_key(dir.path(), "openai").trim() == "exact-new-fixture");
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false, "exact-id save touched the active provider");

    let cleared = gateway
        .shared
        .dispatch("model.disconnect", &json!({"slug": "openai"}), &local)
        .await
        .unwrap();
    assert_eq!(cleared["disconnected"], true);
    assert!(saved_key(dir.path(), "openai").trim().is_empty());
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false, "exact-id disconnect touched the active provider");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_label_alias_ambiguous_refused_and_sole_match_resolves() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    {
        // Two saved endpoints carrying the `openai` label, neither with the
        // label alias as its id: the coarse alias is ambiguous.
        let store =
            mercury_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
        for (id, path) in [("ep-one", "https://api.openai.com/v1"), ("ep-two", "https://api.openai.com/other/v1")] {
            let config = Config {
                base_url: path.into(),
                model: "label-model".into(),
                api_key: "label-old-fixture".into(),
                ..Default::default()
            };
            store.save(Some(id), "Label Endpoint", &config).unwrap();
        }
    }
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let local = peer(true);
    let refused = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "openai-api", "api_key": "ambiguous-fixture"}), &local)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4002);
    assert!(!refused.value().to_string().contains("ambiguous-fixture"));
    let refused = gateway
        .shared
        .dispatch("model.disconnect", &json!({"slug": "openai-api"}), &local)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4005);
    // Exact ids still work after the ambiguous refusals.
    gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "ep-one", "api_key": "ep-one-new-fixture"}), &local)
        .await
        .unwrap();
    assert!(saved_key(dir.path(), "ep-one").trim() == "ep-one-new-fixture");
    gateway.shutdown().await.unwrap();

    // A label carried by exactly one saved endpoint resolves to it.
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    {
        let store =
            mercury_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
        let anthropic = Config {
            base_url: "https://api.anthropic.com/v1".into(),
            model: "anthropic-model".into(),
            api_key: "anthropic-old-fixture".into(),
            ..Default::default()
        };
        store.save(Some("ep-label"), "Anthropic Endpoint", &anthropic).unwrap();
    }
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "anthropic", "api_key": "anthropic-new-fixture"}), &local)
        .await
        .unwrap();
    assert!(saved_key(dir.path(), "ep-label").trim() == "anthropic-new-fixture");
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false, "sole-label save touched the active provider");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_env_disconnect_stays_disconnected_across_reload() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    // Boot key supplied by the environment/config, with no saved record:
    // disconnect must persist a cleared record, not just clear memory.
    let boot = Config {
        base_url: "https://example.test/v1".into(),
        model: "fixture-model".into(),
        api_key: "env-fixture-key".into(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), boot.clone())).await.unwrap();
    let local = peer(true);
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["source"], "environment");
    gateway
        .shared
        .dispatch("model.disconnect", &json!({"slug": "current"}), &local)
        .await
        .unwrap();
    assert!(gateway.shared.provider().api_key.is_empty());
    gateway.shutdown().await.unwrap();

    // The boot-load helper on the same profile stays disconnected even
    // though the boot configuration again carries the environment key ...
    let (config, _route, source) = crate::provider::boot_provider(dir.path(), boot.clone()).unwrap();
    assert!(config.api_key.is_empty(), "environment key resurrected at boot");
    assert!(matches!(source, crate::provider::Source::Profile));

    // ... and so does a full gateway restart in local mode.
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), boot)).await.unwrap();
    assert!(gateway.shared.provider().api_key.is_empty());
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false);
    assert_eq!(shown["source"], "profile");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_save_key_in_local_mode_persists_across_reload() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let boot = model_gateway_config(dir.path()).provider;
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), boot.clone())).await.unwrap();
    let local = peer(true);
    let shown = gateway.shared.dispatch("provider.get", &json!({}), &local).await.unwrap();
    assert_eq!(shown["has_key"], false);
    gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": "local-mode-fixture"}), &local)
        .await
        .unwrap();
    gateway.shutdown().await.unwrap();

    // Local mode (allow_remote=false) boots from the saved record too.
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), boot)).await.unwrap();
    assert_eq!(gateway.shared.provider().api_key, "local-mode-fixture");
    gateway.shutdown().await.unwrap();
}

#[test]
fn model_storage_field_names_both_policies() {
    // Both policy values map to their response names. (In a gateway test
    // build the engine is not cfg(test), so a temp profile always reports
    // owner_only through policy(); the sealed arm is covered here and by
    // the engine's own policy tests.)
    assert_eq!(
        super::super::model::storage_field(mercury_engine::secret::StoragePolicy::SystemStore),
        ("sealed".to_owned(), None)
    );
    assert_eq!(
        super::super::model::storage_field(mercury_engine::secret::StoragePolicy::OwnerOnlyFiles {
            reason: "outside the app data folder"
        }),
        ("owner_only".to_owned(), Some("outside the app data folder".to_owned()))
    );
}

#[tokio::test]
async fn model_store_failures_forward_no_engine_error_text() {
    let dir = tempfile::tempdir().unwrap();
    seal_marker(dir.path());
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    // Corrupt the credential file so every store read fails with engine
    // error text (which names the file); neither verb may forward it.
    fs::write(
        dir.path().join("providers/endpoints.json"),
        "not-json-store-failure-fixture",
    )
    .unwrap();
    for (method, params) in [
        ("model.save_key", json!({"slug": "current", "api_key": "generic-failure-fixture"})),
        ("model.disconnect", json!({"slug": "current"})),
    ] {
        let refused = gateway.shared.dispatch(method, &params, &peer(true)).await.unwrap_err();
        assert_eq!(refused.code, -32602);
        assert_eq!(refused.message, "Provider credentials could not be saved");
        let wire = refused.value().to_string();
        assert!(!wire.contains("not-json-store-failure-fixture"));
        assert!(!wire.contains("generic-failure-fixture"));
        assert!(!wire.contains("endpoints.json"));
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_save_key_reports_storage_policy() {
    // A temp profile outside the app data folder is owner-only in this
    // build, and the save response must say so (with the reason).
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(model_gateway_config(dir.path())).await.unwrap();
    let saved = gateway
        .shared
        .dispatch("model.save_key", &json!({"slug": "current", "api_key": "storage-policy-fixture"}), &peer(true))
        .await
        .unwrap();
    assert_eq!(saved["storage"], "owner_only");
    assert!(saved["storage_reason"].as_str().is_some_and(|reason| !reason.is_empty()));
    assert!(!saved.to_string().contains("storage-policy-fixture"));
    gateway.shutdown().await.unwrap();
}
