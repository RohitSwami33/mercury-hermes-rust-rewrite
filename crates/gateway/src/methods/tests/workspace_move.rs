use super::*;
use crate::teams::resource_scope;
use reliquary_governance::{
    Assignment, HostAction, MemberId, Permission, PolicyChange, PolicyMutation, RequestId,
    RoleDefinition, RoleId, ScopeDefinition, ScopeKind,
};

#[tokio::test]
async fn workspace_move_rehomes_stored_and_live_sessions_with_validation() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let live_sid = call("session.create", json!({"title":"Live chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":live_sid})).await.unwrap();
    let kept_sid = gateway.shared.library.create_session(None, Some("Kept visible")).unwrap().id;

    // workspace.move: stored re-home, live follow, and validation.
    let folder = dir.path().join("moved-workspace");
    std::fs::create_dir(&folder).unwrap();
    let canonical = std::fs::canonicalize(&folder).unwrap();
    assert!(call("session.workspace.move", json!({"cwd":folder})).await.unwrap_err().message.contains("session_key required"));
    assert!(call("session.workspace.move", json!({"session_key":kept_sid})).await.unwrap_err().message.contains("cwd"), "cwd is required");
    assert!(call("session.workspace.move", json!({"session_key":kept_sid,"cwd":dir.path().join("missing")})).await.unwrap_err().message.contains("does not exist"));
    assert_eq!(call("session.workspace.move", json!({"session_key":"missing-session","cwd":folder})).await.unwrap_err().code, 4004);
    // Both addresses at once, naming different chats: refused, nothing moves.
    let smuggled = call("session.workspace.move", json!({"session_id":kept_sid,"session_key":live_sid,"cwd":folder})).await.unwrap_err();
    assert!(smuggled.message.contains("disagree"), "{smuggled:?}");
    assert_eq!(gateway.shared.library.workspace_for_session(&kept_sid).unwrap(), None);
    assert_eq!(gateway.shared.library.workspace_for_session(&live_sid).unwrap(), None);
    assert!(!gateway.shared.sessions.lock().await.contains_key(&kept_sid));
    let kept_dir = gateway.shared.library.session_dir(&kept_sid).unwrap();
    let mut saved = Settings::read(&kept_dir).unwrap();
    saved.cwd = Some(dir.path().to_owned());
    saved.cwd_explicit = true;
    saved.save(&kept_dir).unwrap();
    let moved = call("session.workspace.move", json!({"session_key":kept_sid,"cwd":folder})).await.unwrap();
    assert_eq!(moved["cwd"], json!(canonical));
    assert_eq!(moved["branch"], Value::Null, "a plain folder has no git branch: {moved:?}");
    assert_eq!(gateway.shared.library.workspace_for_session(&kept_sid).unwrap(), Some(canonical.clone()));
    let reopened = gateway.shared.session(&kept_sid).await.unwrap();
    assert_eq!(lock(&reopened.settings).cwd.as_deref(), Some(canonical.as_path()));
    drop(reopened);
    // A live session follows the move in its own info view.
    let live_moved = call("session.workspace.move", json!({"session_key":live_sid,"cwd":folder})).await.unwrap();
    assert_eq!(live_moved["cwd"], json!(canonical));
    let info = call("session.info", json!({"session_id":live_sid})).await.unwrap();
    assert_eq!(info["cwd"], json!(canonical.to_string_lossy()));
    assert_eq!(info["project_id"], json!(gateway.shared.library.session(&live_sid).unwrap().project_id));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_member_cannot_smuggle_a_move_across_scopes() {
    use reliquary_governance::MembershipSource;

    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let (site, docs) = (home.path().join("site"), home.path().join("docs"));
    fs::create_dir(&site).unwrap();
    fs::create_dir(&docs).unwrap();
    let mut config = GatewayConfig::new(home.path(), Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() });
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = gateway.shared.clone();
    let library = shared.library.clone();
    let site_project = library.create_project(&site, Some("Site"), false).unwrap();
    let primary_docs = home.path().join("docs-primary");
    fs::create_dir(&primary_docs).unwrap();
    let docs_project = library.create_project(&primary_docs, Some("Docs"), false).unwrap();
    library.add_folder(&docs_project.id, &docs, None, false).unwrap();
    let with_turn = |summary: &mercury_library::SessionSummary| {
        let mut history = mercury_engine::History::default();
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: "a question".to_owned(),
            model: "fixture".to_owned(),
            entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
            status: mercury_engine::Status::Complete,
        });
        mercury_engine::restore_conversation(&summary.directory, serde_json::to_value(&history).unwrap()).unwrap();
    };
    let site_parent = library.create_session(Some(&site_project.id), Some("Site parent")).unwrap();
    with_turn(&site_parent);
    let docs_chat = library.create_session(Some(&docs_project.id), Some("Docs chat")).unwrap();

    let identity = auth::mercury::VerifiedIdentity { issuer: "https://accounts.google.com".into(), subject: "stored-move-fixture".into() };
    let catalog = shared.auth.teams.initialize(&identity.issuer, reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let profile = catalog.profile();
    let site_scope = resource_scope(profile, ScopeKind::Project, &site_project.id);
    let docs_scope = resource_scope(profile, ScopeKind::Project, &docs_project.id);
    let member = MemberId::new();
    let role = RoleId::new();
    let granted = catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::SetScope { scope: site_scope, definition: ScopeDefinition { name: "Site".into(), kind: ScopeKind::Project, rels: Default::default() } },
                    PolicyChange::SetScope { scope: docs_scope, definition: ScopeDefinition { name: "Docs".into(), kind: ScopeKind::Project, rels: Default::default() } },
                    PolicyChange::AddMember { member, source: MembershipSource::Teams, identity: identity.policy_binding() },
                    PolicyChange::CreateRole {
                        role,
                        definition: RoleDefinition {
                            name: "Participate".into(),
                            tier: 0,
                            permissions: [
                                Permission::Access,
                                Permission::CreateSession,
                                Permission::ViewSession,
                                Permission::Host(HostAction::new("mercury.set_session_cwd").unwrap()),
                                Permission::Host(HostAction::new("mercury.archive_session").unwrap()),
                            ].into(),
                            scopes: [site_scope, docs_scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(Assignment { member, role, scope: site_scope }),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let peer = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity.clone())),
        member: Some(actor),
        principal: None,
        allow_unattached: false,
    };
    let call = |method: &str, params: Value| {
        let shared = shared.clone();
        let peer = peer.clone();
        let method = method.to_owned();
        async move { shared.dispatch(&method, &params, &peer).await }
    };

    // IDOR: authorized on the Site chat, smuggling the Docs chat as
    // session_key must not move it.
    let smuggled = call("session.workspace.move", json!({"session_id":site_parent.id,"session_key":docs_chat.id,"cwd":site})).await.unwrap_err();
    assert_eq!(smuggled.code, 4403, "{smuggled:?}");
    assert_eq!(library.session(&docs_chat.id).unwrap().project_id.as_deref(), Some(docs_project.id.as_str()));
    assert_eq!(library.workspace_for_session(&docs_chat.id).unwrap(), Some(fs::canonicalize(&primary_docs).unwrap()));

    // Destination scope: moving the Site chat into Docs needs Docs too.
    let dest = call("session.workspace.move", json!({"session_id":site_parent.id,"cwd":docs})).await.unwrap_err();
    assert_eq!(dest.code, 4403, "{dest:?}");
    assert_eq!(library.session(&site_parent.id).unwrap().project_id.as_deref(), Some(site_project.id.as_str()));
    // Moving within Site (source and destination scope agree) works.
    call("session.workspace.move", json!({"session_id":site_parent.id,"cwd":site})).await.unwrap();

    // Granting Docs opens the same move.
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: granted.revision,
                changes: vec![PolicyChange::AssignRole(Assignment { member, role, scope: docs_scope })],
            },
        )
        .unwrap();
    call("session.workspace.move", json!({"session_id":site_parent.id,"cwd":docs})).await.unwrap();
    assert_eq!(library.session(&site_parent.id).unwrap().project_id.as_deref(), Some(docs_project.id.as_str()));
    let reopened = shared.session(&site_parent.id).await.unwrap();
    assert_eq!(lock(&reopened.settings).cwd.as_deref(), Some(fs::canonicalize(&docs).unwrap().as_path()));
    drop(reopened);

    // Replace the authorized destination at the same path between pre-auth and the handler.
    let pending = library.create_session(Some(&site_project.id), Some("Pending move")).unwrap();
    let params = json!({"session_id":pending.id,"cwd":docs});
    shared.authorize_member_rpc(peer.member.as_ref().unwrap(), "session.workspace.move", &params).unwrap();
    library.delete_project(&docs_project.id, |_| Ok(())).unwrap();
    let replacement = library.create_project(&docs, Some("New Docs"), false).unwrap();
    assert_ne!(replacement.id, docs_project.id);
    let refused = shared.session_workspace_move(&params, &peer).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert_eq!(library.session(&pending.id).unwrap().project_id.as_deref(), Some(site_project.id.as_str()));
    drop(shared);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_member_needs_cwd_permission_on_the_scopes_a_live_branch_touches() {
    use reliquary_governance::MembershipSource;

    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let (site, docs) = (home.path().join("site"), home.path().join("docs"));
    fs::create_dir(&site).unwrap();
    fs::create_dir(&docs).unwrap();
    let mut config = GatewayConfig::new(home.path(), Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() });
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = gateway.shared.clone();
    let library = shared.library.clone();
    let site_project = library.create_project(&site, Some("Site"), false).unwrap();
    let docs_project = library.create_project(&docs, Some("Docs"), false).unwrap();
    let with_turn = |summary: &mercury_library::SessionSummary| {
        let mut history = mercury_engine::History::default();
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: "a question".to_owned(),
            model: "fixture".to_owned(),
            entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
            status: mercury_engine::Status::Complete,
        });
        mercury_engine::restore_conversation(&summary.directory, serde_json::to_value(&history).unwrap()).unwrap();
    };
    let site_parent = library.create_session(Some(&site_project.id), Some("Site parent")).unwrap();
    with_turn(&site_parent);
    let docs_parent = library.create_session(Some(&docs_project.id), Some("Docs parent")).unwrap();
    with_turn(&docs_parent);

    let identity = auth::mercury::VerifiedIdentity { issuer: "https://accounts.google.com".into(), subject: "branch-create-fixture".into() };
    let catalog = shared.auth.teams.initialize(&identity.issuer, reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let profile = catalog.profile();
    let site_scope = resource_scope(profile, ScopeKind::Project, &site_project.id);
    let docs_scope = resource_scope(profile, ScopeKind::Project, &docs_project.id);
    let peer_for = |identity: &auth::mercury::VerifiedIdentity| {
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity.clone())),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        }
    };

    // A member who may create in Site and only view in Docs must not
    // branch a Docs parent by naming the Site project: the child
    // inherits the parent's project, so creation is authorized on the
    // parent's scope.
    let member2 = MemberId::new();
    let (site_role, docs_role) = (RoleId::new(), RoleId::new());
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::SetScope { scope: site_scope, definition: ScopeDefinition { name: "Site".into(), kind: ScopeKind::Project, rels: Default::default() } },
                    PolicyChange::SetScope { scope: docs_scope, definition: ScopeDefinition { name: "Docs".into(), kind: ScopeKind::Project, rels: Default::default() } },
                    PolicyChange::AddMember { member: member2, source: MembershipSource::Teams, identity: identity.policy_binding() },
                    PolicyChange::CreateRole {
                        role: site_role,
                        definition: RoleDefinition {
                            name: "SiteCreator".into(),
                            tier: 0,
                            permissions: [Permission::Access, Permission::CreateSession, Permission::ViewSession].into(),
                            scopes: [site_scope].into(),
                        },
                    },
                    // No `Access` here: it implies create/view/use on
                    // the scope, which would hide the missing create.
                    PolicyChange::CreateRole {
                        role: docs_role,
                        definition: RoleDefinition {
                            name: "DocsViewer".into(),
                            tier: 0,
                            permissions: [Permission::ViewSession].into(),
                            scopes: [docs_scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(Assignment { member: member2, role: site_role, scope: site_scope }),
                    PolicyChange::AssignRole(Assignment { member: member2, role: docs_role, scope: docs_scope }),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let peer2 = peer_for(&identity);
    let smuggled = shared
        .dispatch("session.branch", &json!({"session_id":docs_parent.id,"project_id":site_project.id}), &peer2)
        .await
        .unwrap_err();
    assert_eq!(smuggled.code, 4403, "{smuggled:?}");
    assert_eq!(library.branches(&docs_parent.id).unwrap().len(), 0, "the refused branch copies nothing");
    // Branching the Site parent works on the parent's own scope.
    let before = library.branches(&site_parent.id).unwrap().len();
    shared.dispatch("session.branch", &json!({"session_id":site_parent.id}), &peer2).await.unwrap();
    let branches = library.branches(&site_parent.id).unwrap();
    assert_eq!(branches.len(), before + 1);
    assert_eq!(branches.last().unwrap().project_id.as_deref(), Some(site_project.id.as_str()));
    drop(shared);
    gateway.shutdown().await.unwrap();
}
