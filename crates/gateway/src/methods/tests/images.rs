use super::*;

#[tokio::test]
async fn image_attach_refuses_a_member_peer_over_dispatch() {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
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
        subject: "image-member-fixture".into(),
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
    let local = peer(true);
    let sid = shared.dispatch("session.create", &json!({"title":"Images"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let host = home.path().join("host-pixel.png");
    fs::write(&host, b"\x89PNG\r\n\x1a\nfixture").unwrap();
    let refused = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":host}), &member)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert!(lock(&shared.session(&sid).await.unwrap().view).authority.staged.is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn image_staging_refuses_beyond_count_and_combined_caps() {
    use base64::Engine as _;
    let png = |width: u32, size: usize| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.resize(size.max(data.len()), 0);
        data
    };
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let sid = shared.dispatch("session.create", &json!({"title":"Images"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    let attach = |bytes: Vec<u8>| {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let sid = sid.clone();
        let local = local.clone();
        async move { shared.dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded}), &local).await }
    };
    // Combined cap: two 3 MiB snapshots stage, the third (9 MiB) refuses.
    let first = attach(png(1, 3 * 1024 * 1024)).await.unwrap();
    attach(png(2, 3 * 1024 * 1024)).await.unwrap();
    let probe = attach(png(3, 3 * 1024 * 1024)).await.unwrap_err();
    assert!(probe.message.contains("combined limit"), "{}", probe.message);
    assert_eq!(lock(&shared.session(&sid).await.unwrap().view).authority.staged.len(), 2);
    // Detaching frees combined room; the same bytes then stage.
    shared.dispatch("image.detach", &json!({"session_id":sid,"path":first["path"].clone()}), &local).await.unwrap();
    attach(png(3, 3 * 1024 * 1024)).await.unwrap();
    // Count cap: fill to eight distinct snapshots, the ninth refuses.
    for width in 10..16 {
        attach(png(width, 64)).await.unwrap();
    }
    let probe = attach(png(99, 64)).await.unwrap_err();
    assert!(probe.message.contains("too many staged"), "{}", probe.message);
    assert_eq!(lock(&shared.session(&sid).await.unwrap().view).authority.staged.len(), 8);
    gateway.shutdown().await.unwrap();
}
