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

async fn live_workspace_fixture(root: &Path) -> (RunningGateway, Arc<LiveSession>, String, PathBuf) {
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(root, config)).await.unwrap();
    let library = &gateway.shared.library;
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let source = source.canonicalize().unwrap();
    fs::write(source.join("keep.txt"), "unchanged").unwrap();
    let project = library.create_project(&source, Some("Source"), false).unwrap();
    let chat = library.create_session(Some(&project.id), Some("Keep this chat")).unwrap();
    let mut saved = Settings::read(&chat.directory).unwrap();
    saved.cwd = Some(source.clone());
    saved.cwd_explicit = true;
    saved.shell_policy = Some(shell_exec::Policy { cwd: source.clone(), backend: shell_exec::backend(root) });
    saved.save(&chat.directory).unwrap();
    let live = gateway.shared.session(&chat.id).await.unwrap();
    let member_home = root.join("member");
    fs::create_dir(&member_home).unwrap();
    let member = live.engine.lock().await.profile_variant(&member_home, &chat.id).unwrap();
    live.member_engines.lock().await.insert("member".into(), member);
    (gateway, live, chat.id, source)
}

async fn assert_workspace(live: &LiveSession, project: &str, cwd: &Path) {
    assert_eq!(lock(&live.summary).project_id.as_deref(), Some(project));
    let saved = Settings::read(&live.dir).unwrap();
    assert_eq!(saved.cwd.as_deref(), Some(cwd));
    assert!(saved.cwd_explicit);
    assert_eq!(saved.shell_policy.unwrap().cwd, cwd);
    assert_eq!(lock(&live.settings).cwd.as_deref(), Some(cwd));
    assert_eq!(live.engine.lock().await.workspace_root(), cwd);
    assert_eq!(live.member_engines.lock().await["member"].workspace_root(), cwd);
}

#[tokio::test]
async fn live_write_failure_leaves_every_writer_and_reopen_at_the_original_project() {
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, id, source) = live_workspace_fixture(home.path()).await;
    let library = &gateway.shared.library;
    let project = library.session(&id).unwrap().project_id.unwrap();
    let revision = library.catalog_revision();
    let before = gateway.shared.info(&live);
    let target = home.path().join("unpublished");
    fs::create_dir(&target).unwrap();
    // Block the actual final rename, keeping the old settings intact for reopen.
    let settings = live.dir.join("gateway.json");
    let backup = live.dir.join("previous-settings");
    fs::rename(&settings, &backup).unwrap();
    fs::create_dir(&settings).unwrap();
    let error = gateway.shared.dispatch("session.workspace.move", &json!({
        "session_id":id, "cwd":target
    }), &peer(true)).await.unwrap_err();
    fs::remove_dir(&settings).unwrap();
    fs::rename(&backup, &settings).unwrap();
    assert!(error.message.contains("Could not save gateway settings"), "{error:?}");
    assert_eq!(gateway.shared.info(&live), before);
    assert_eq!(library.catalog_revision(), revision);
    assert_eq!(library.projects().unwrap().len(), 1);
    assert_eq!(library.workspace_for_session(&id).unwrap().as_deref(), Some(source.as_path()));
    assert_workspace(&live, &project, &source).await;
    gateway.shared.sessions.lock().await.remove(&id);
    drop(live);
    let reopened = gateway.shared.session(&id).await.unwrap();
    assert_eq!(lock(&reopened.summary).project_id.as_deref(), Some(project.as_str()));
    assert_eq!(lock(&reopened.settings).cwd.as_deref(), Some(source.as_path()));
    assert_eq!(reopened.engine.lock().await.workspace_root(), source);
    assert_eq!(fs::read_to_string(source.join("keep.txt")).unwrap(), "unchanged");
    drop(reopened);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_moves_and_an_outdated_folder_list_publish_only_one_workspace() {
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, id, source) = live_workspace_fixture(home.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let revision = call("projects.list", json!({})).await.unwrap()["catalog_revision"].as_i64().unwrap();
    let before = lock(&live.view).revision;
    let left = home.path().join("left");
    let right = home.path().join("right");
    fs::create_dir(&left).unwrap();
    fs::create_dir(&right).unwrap();
    let params = |path: &Path| json!({"session_id":id,"cwd":path,"expected_catalog_revision":revision});
    let (first, second) = tokio::join!(
        call("session.workspace.move", params(&left)),
        call("session.workspace.move", params(&right)),
    );
    let (accepted, rejected) = match (first, second) {
        (Ok(value), Err(_)) => (value, right),
        (Err(_), Ok(value)) => (value, left),
        result => panic!("expected one accepted move, got {result:?}"),
    };
    let destination = PathBuf::from(accepted["cwd"].as_str().unwrap());
    assert_ne!(destination, rejected.canonicalize().unwrap());
    assert!(call("session.workspace.move", params(&rejected)).await.is_err());
    let library = &gateway.shared.library;
    let current = library.session(&id).unwrap();
    assert_eq!(current.title, "Keep this chat");
    assert_eq!(library.projects().unwrap().len(), 2);
    assert_eq!(library.workspace_for_session(&id).unwrap(), Some(destination.clone()));
    assert_eq!(lock(&live.view).revision, before + 1);
    assert_workspace(&live, current.project_id.as_deref().unwrap(), &destination).await;
    assert_eq!(fs::read_to_string(source.join("keep.txt")).unwrap(), "unchanged");
    assert_eq!(fs::read_dir(rejected).unwrap().count(), 0);
    drop(live);
    gateway.shutdown().await.unwrap();
}

fn imported_workspace_chat(library: &Library, source: &Path, project: &str) -> SessionSummary {
    let database = source.join("source.db");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL);
         INSERT INTO sessions VALUES ('old','cli',1600000000);
         CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL);
         INSERT INTO messages VALUES (1,'old','user','Original question',1600000000);
         INSERT INTO messages VALUES (2,'old','assistant','Original answer',1600000001);"
    ).unwrap();
    drop(connection);
    let history = mercury_library::UpstreamHistory::open(&database).unwrap();
    library.import_upstream(&history, "old", Some(project)).unwrap().session
}

#[test]
fn an_import_rechecks_the_saved_choice_and_project_even_when_the_directory_matches() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::open(root.path().join("profile")).unwrap();
    let primary = root.path().join("primary");
    let extra = root.path().join("extra");
    fs::create_dir(&primary).unwrap();
    fs::create_dir(&extra).unwrap();
    let primary = primary.canonicalize().unwrap();
    let extra = extra.canonicalize().unwrap();
    let project = library.create_project(&primary, None, false).unwrap();
    let chat = imported_workspace_chat(&library, root.path(), &project.id);
    let mut original = Settings::read_for_open(&chat.directory, &chat.id).unwrap();
    original.cwd = Some(primary.clone());
    original.save(&chat.directory).unwrap();
    let check = |settings: &Settings, opened: &Path| settings.verify_import_workspace(&library, &chat, Some(opened));
    check(&original, &primary).unwrap();
    assert_eq!(check(&original, &extra).unwrap_err().code, 4001);

    let mut changed = original.clone();
    changed.cwd_explicit = true;
    changed.save(&chat.directory).unwrap();
    assert_eq!(check(&original, &primary).unwrap_err().code, 4001);
    changed = original.clone();
    changed.cwd = Some(extra.clone());
    changed.save(&chat.directory).unwrap();
    assert_eq!(changed.opening_workspace(&library, &chat.id).unwrap(), Some(primary.clone()));
    assert_eq!(check(&original, &primary).unwrap_err().code, 4001);
    changed = original.clone();
    changed.source = format!("{}-changed", original.source);
    changed.save(&chat.directory).unwrap();
    assert_eq!(check(&original, &primary).unwrap_err().code, 4001);

    original.cwd_explicit = true;
    original.save(&chat.directory).unwrap();
    check(&original, &primary).unwrap();
    library.move_session_workspace(&chat.id, &extra).unwrap();
    assert_eq!(check(&original, &primary).unwrap_err().code, 4001);
}

#[test]
fn scheduled_and_explicit_workspaces_keep_their_own_missing_directory_rules() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::open(root.path().join("profile")).unwrap();
    let project = library.create_project(library.root(), None, false).unwrap();
    let chat = library.create_session(Some(&project.id), None).unwrap();
    let parent = root.path().canonicalize().unwrap();
    let missing = parent.join("gone").join("nested");
    let mut settings = Settings::default();
    settings.cwd = Some(missing.clone());
    assert_eq!(settings.opening_workspace(&library, &chat.id).unwrap().as_deref(), Some(library.root()));
    settings.cwd_explicit = true;
    assert_eq!(settings.opening_workspace(&library, &chat.id).unwrap(), Some(parent));
    settings.source = "scheduled".into();
    settings.cwd_explicit = false;
    assert_eq!(settings.opening_workspace(&library, &chat.id).unwrap(), Some(missing));
}

#[tokio::test]
async fn an_imported_chat_reopens_in_the_selected_secondary_folder() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(&profile, config.clone())).await.unwrap();
    let library = &gateway.shared.library;
    let folder = |name: &str| {
        let path = root.path().join(name);
        fs::create_dir(&path).unwrap();
        path.canonicalize().unwrap()
    };
    let original = folder("original");
    let old = library.create_project(&original, Some("Old"), false).unwrap();
    let chat = imported_workspace_chat(library, root.path(), &old.id);
    fs::rename(&original, root.path().join("moved")).unwrap();
    let primary = folder("primary");
    let extra = folder("secondary");
    let target = library.create_project_with_folders(&primary, Some("Two folders"), false, std::slice::from_ref(&extra)).unwrap();

    let local = peer(true);
    let inspect = json!({"workspace_session_id":chat.id});
    let before = gateway.shared.dispatch("projects.list", &inspect, &local).await.unwrap();
    assert_eq!(before["workspace"]["missing"], true);
    let params = json!({"session_id":chat.id,"cwd":extra, "expected_catalog_revision":before["catalog_revision"]});
    let saved = gateway.shared.dispatch("session.workspace.move", &params, &local).await.unwrap();
    assert_eq!(saved["cwd"], json!(extra));
    assert_eq!(library.workspace_for_session(&chat.id).unwrap().as_ref(), Some(&primary));
    let opened = gateway.shared.session(&chat.id).await.unwrap();
    assert_eq!(lock(&opened.summary).project_id.as_ref(), Some(&target.id));
    assert_eq!(opened.engine.lock().await.workspace_root(), extra);
    let after = gateway.shared.dispatch("projects.list", &inspect, &local).await.unwrap();
    assert_eq!(after["workspace"]["missing"], false);
    assert_eq!(after["workspace"]["cwd"], json!(extra));
    drop(opened);
    gateway.shutdown().await.unwrap();

    let reopened = Gateway::start(GatewayConfig::new(&profile, config)).await.unwrap();
    let live = reopened.shared.session(&chat.id).await.unwrap();
    assert_eq!(live.engine.lock().await.workspace_root(), extra);
    assert_eq!(lock(&live.settings).cwd.as_ref(), Some(&extra));
    assert_eq!(lock(&live.summary).project_id.as_ref(), Some(&target.id));
    drop(live);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_status_rebases_a_saved_chat_after_its_profile_is_renamed() {
    let home = tempfile::tempdir().unwrap();
    let original = home.path().join("original-profile");
    let renamed = home.path().join("renamed-profile");
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(&original, config.clone())).await.unwrap();
    let chat = gateway.shared.library.create_session(None, Some("Keep this chat")).unwrap();
    let workspace = chat.directory.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = workspace.canonicalize().unwrap();
    let mut settings = Settings::read(&chat.directory).unwrap();
    settings.cwd = Some(workspace.clone());
    settings.cwd_explicit = true;
    settings.save(&chat.directory).unwrap();
    gateway.shutdown().await.unwrap();
    fs::rename(&original, &renamed).unwrap();

    let gateway = Gateway::start(GatewayConfig::new(&renamed, config)).await.unwrap();
    let directory = gateway.shared.library.session(&chat.id).unwrap().directory;
    let expected = directory.join("workspace").canonicalize().unwrap();
    let status = gateway.shared.dispatch("projects.list", &json!({"workspace_session_id":chat.id}), &peer(true)).await.unwrap();
    assert_eq!(status["workspace"]["missing"], false);
    assert_eq!(status["workspace"]["cwd"], json!(expected));
    assert_ne!(expected, workspace);
    assert!(!workspace.exists());
    assert_eq!(Settings::read(&directory).unwrap().cwd, Some(workspace), "inspection leaves the saved settings unchanged");
    assert!(!gateway.shared.sessions.lock().await.contains_key(&chat.id), "inspection does not resume the chat");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn recovery_works_without_reopening_a_vanished_directory() {
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, id, source) = live_workspace_fixture(home.path()).await;
    let destination = home.path().join("relocated");
    fs::rename(&source, &destination).unwrap();
    let local = peer(true);
    let inspect = json!({"workspace_session_id":id});
    let status = gateway.shared.dispatch("projects.list", &inspect, &local).await.unwrap();
    assert_eq!(status["workspace"]["missing"], true);
    assert_eq!(status["workspace"]["cwd"], json!(source));
    let params = json!({"session_id":id, "cwd":destination,"expected_catalog_revision":status["catalog_revision"]});
    gateway.shared.dispatch("session.workspace.move", &params, &local).await.unwrap();
    let canonical = destination.canonicalize().unwrap();
    let project = gateway.shared.library.session(&id).unwrap().project_id.unwrap();
    assert_workspace(&live, &project, &canonical).await;
    let status = gateway.shared.dispatch("projects.list", &inspect, &local).await.unwrap();
    assert_eq!(status["workspace"]["missing"], false);
    assert_eq!(status["workspace"]["root"], json!(canonical));
    assert_eq!(status["workspace"]["project_id"], project);
    assert!(!source.exists());
    assert_eq!(fs::read_to_string(destination.join("keep.txt")).unwrap(), "unchanged");
    drop(live);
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
    let private = call("projects.list", json!({"workspace_session_id":docs_chat.id})).await.unwrap_err();
    assert_eq!(private.code, 4403);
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
