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

#[tokio::test]
async fn image_attach_bytes_submit_consumes_and_detach_drops_and_path_needs_local_native() {
    use base64::Engine as _;
    let png = |width: u32, height: u32| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
    };
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let remote = peer(false);
    let sid = shared.dispatch("session.create", &json!({"title":"Images"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();

    // attach_bytes stages the snapshot and answers the upstream meta shape.
    let bytes = png(2, 3);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let attached = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.png"}), &local)
        .await
        .unwrap();
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["name"], "pixel.png");
    assert_eq!(attached["width"], 2);
    assert_eq!(attached["height"], 3);
    assert_eq!(attached["token_estimate"], 85);
    assert_eq!(attached["bytes"], bytes.len());
    assert_eq!(attached["count"], 1);
    let staged_path = attached["path"].as_str().unwrap().to_owned();
    assert!(staged_path.contains("attachments"), "{staged_path}");
    // The `data` alias and a data-URL wrapper decode the same way.
    let aliased = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"data":format!("data:image/png;base64,{encoded}")}), &local)
        .await
        .unwrap();
    assert_eq!(aliased["path"], staged_path);
    assert_eq!(aliased["name"], "image.png");

    // Strict keys and content refusals leave the staged set untouched.
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"surprise":true}), &local)
        .await
        .unwrap_err();
    assert_eq!(probe.data["reason"], "invalid_params", "{probe:?}");
    let probe = shared.dispatch("image.attach_bytes", &json!({"session_id":sid}), &local).await.unwrap_err();
    assert!(probe.message.contains("content_base64 required"), "{}", probe.message);
    let text_b64 = base64::engine::general_purpose::STANDARD.encode(b"plain text, not an image");
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":text_b64,"filename":"notes.png"}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("unsupported image"), "{}", probe.message);
    // A filename declaring a different image type than the magic bytes
    // prove refuses; the error names the file only, never the payload.
    let mismatch = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.jpg"}), &local)
        .await
        .unwrap_err();
    assert!(mismatch.message.contains("does not match"), "{}", mismatch.message);
    assert!(!mismatch.message.contains(&encoded[..16]), "{}", mismatch.message);
    let mut oversize = b"\x89PNG\r\n\x1a\n".to_vec();
    oversize.resize(4 * 1024 * 1024 + 1, 0);
    let oversize_b64 = base64::engine::general_purpose::STANDARD.encode(&oversize);
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":oversize_b64}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("4 MiB"), "{}", probe.message);
    assert!(!probe.message.contains(&oversize_b64[..32]), "{}", probe.message);
    let live = shared.session(&sid).await.unwrap();
    assert_eq!(lock(&live.view).authority.staged.len(), 1);

    // Detach drops the staged snapshot; submitting it afterwards refuses.
    let missed = shared
        .dispatch("image.detach", &json!({"session_id":sid,"path":"/nowhere"}), &local)
        .await
        .unwrap();
    assert_eq!(missed, json!({"detached":false,"count":1}));
    let detached = shared
        .dispatch("image.detach", &json!({"session_id":sid,"path":staged_path.clone()}), &local)
        .await
        .unwrap();
    assert_eq!(detached, json!({"detached":true,"count":0}));
    let probe = shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"after-detach","text":"look","attachments":[{"path":staged_path,"mime":"image/png"}]}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("not staged"), "{}", probe.message);

    // Re-attaching and submitting consumes the staged image into the receipt.
    let reattached = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.png"}), &local)
        .await
        .unwrap();
    shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"image-1","text":"look","attachments":[{"path":reattached["path"].clone(),"mime":"image/png"}]}), &local)
        .await
        .unwrap();
    let receipt_attachments = {
        let view = lock(&live.view);
        view.authority.receipts.back().unwrap().attachments.clone()
    };
    assert_eq!(receipt_attachments.len(), 1);
    assert_eq!(receipt_attachments[0].media_type, "image/png");
    assert_eq!(receipt_attachments[0].name, "pixel.png");

    // The path variant reads a host file for a local-native peer only.
    let host = dir.path().join("host-pixel.png");
    fs::write(&host, png(6, 7)).unwrap();
    let refused = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":host}), &remote)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert_eq!(refused.data["reason"], "permission_denied");
    let by_path = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":host}), &local)
        .await
        .unwrap();
    assert_eq!(by_path["name"], "host-pixel.png");
    assert_eq!(by_path["width"], 6);
    assert_eq!(by_path["height"], 7);
    let missing = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":dir.path().join("missing.png")}), &local)
        .await
        .unwrap_err();
    assert!(missing.message.contains("image not found"), "{}", missing.message);
    let fake = dir.path().join("fake.png");
    fs::write(&fake, b"plain text in image clothing").unwrap();
    let probe = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":fake}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("unsupported image"), "{}", probe.message);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn small_verbs_input_detect_drop_stages_image_and_file_text() {
    let png = |width: u32, height: u32| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
    };
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let folder = tempfile::tempdir().unwrap();
    let sid = call("session.create", json!({"title": "Drops", "cwd": folder.path()})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id": sid})).await.unwrap();

    let shot = folder.path().join("shot.png");
    fs::write(&shot, png(3, 2)).unwrap();
    let dropped = call("input.detect_drop", json!({"session_id": sid, "text": shot})).await.unwrap();
    assert_eq!(dropped["matched"], true);
    assert_eq!(dropped["is_image"], true);
    assert_eq!(dropped["name"], "shot.png");
    assert_eq!(dropped["width"], 3);
    assert_eq!(dropped["height"], 2);
    assert_eq!(dropped["count"], 1);
    assert_eq!(dropped["text"], "[User attached image: shot.png]");
    assert_ne!(dropped["path"], shot.display().to_string(), "image drops stage a snapshot like image.attach");
    let again = call("input.detect_drop", json!({"session_id": sid, "text": shot})).await.unwrap();
    assert_eq!(again["count"], 1, "the same dropped image stages once");

    let note = folder.path().join("note.txt");
    fs::write(&note, "hello").unwrap();
    let canonical = fs::canonicalize(&note).unwrap();
    let file = call("input.detect_drop", json!({"session_id": sid, "text": format!("{} please read", note.display())})).await.unwrap();
    assert_eq!(file["matched"], true);
    assert_eq!(file["is_image"], false);
    assert_eq!(file["path"], canonical.display().to_string());
    assert_eq!(file["name"], "note.txt");
    assert_eq!(file["text"], format!("[User attached file: {}]\nplease read", canonical.display()));
    // Relative drops resolve against the session cwd.
    let relative = call("input.detect_drop", json!({"session_id": sid, "text": "./note.txt"})).await.unwrap();
    assert_eq!(relative["path"], canonical.display().to_string());

    for text in ["hello there", "/definitely/not/here.png", "", "   "] {
        let plain = call("input.detect_drop", json!({"session_id": sid, "text": text})).await.unwrap();
        assert_eq!(plain, json!({"matched": false}), "{text:?}");
    }
    for params in [
        json!({"session_id": sid, "text": 42}),
        json!({"text": "x"}),
        json!({"session_id": sid, "bogus": 1}),
    ] {
        let refused = call("input.detect_drop", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn small_verbs_detect_drop_fence_refuses_member_before_any_probing() {
    use reliquary_governance::{
        Assignment, HostAction, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId,
    };
    let png = |width: u32, height: u32| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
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
        subject: "drop-member-fixture".into(),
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
                            name: "Attach".into(),
                            tier: 0,
                            permissions: [
                                Permission::Access,
                                Permission::ViewSession,
                                Permission::UseSession,
                                Permission::Host(HostAction::new("mercury.attach_files").unwrap()),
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
    let local = peer(true);
    let folder = tempfile::tempdir().unwrap();
    let sid = shared
        .dispatch("session.create", &json!({"title":"Drops","cwd":folder.path()}), &local)
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let live = shared.session(&sid).await.unwrap();
    member.subscribe(&live, &sid);

    // The member holds `attach_files`, but dispatch denies members this
    // method outright (`member_session_effect`); the handler fence is
    // the second layer grant and remote peers meet on their way in.
    // Exercise it directly: it must refuse before any probing, for a
    // text drop and an image drop alike, leaking neither existence
    // nor path.
    let note = folder.path().join("note.txt");
    fs::write(&note, "hello").unwrap();
    let shot = folder.path().join("shot.png");
    fs::write(&shot, png(3, 2)).unwrap();
    let dispatched = shared
        .dispatch("input.detect_drop", &json!({"session_id": sid, "text": &note}), &member)
        .await
        .unwrap_err();
    assert!(!dispatched.message.contains("note.txt"), "{}", dispatched.message);
    for path in [&note, &shot] {
        let refused = shared
            .native_detect_drop(&json!({"session_id": sid, "text": path}), &member)
            .await
            .unwrap_err();
        assert_eq!(refused.code, 4403, "{refused:?}");
        assert_eq!(refused.data["reason"], "permission_denied", "{refused:?}");
        assert!(
            refused.message.contains("private profile client"),
            "{}",
            refused.message
        );
        assert!(
            !refused.message.contains("note.txt") && !refused.message.contains("shot.png"),
            "{}",
            refused.message
        );
    }
    assert!(lock(&live.view).authority.staged.is_empty(), "a fenced drop stages nothing");
    gateway.shutdown().await.unwrap();
}
