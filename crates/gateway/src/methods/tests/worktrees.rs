use super::*;

fn git(root: &Path, args: &[&str]) {
    let result = std::process::Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", root.join("empty-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn checkouts(root: &Path) {
    git(root, &["init", "-q", "repos/main"]);
    git(
        root,
        &[
            "-C",
            "repos/main",
            "commit",
            "--allow-empty",
            "-qm",
            "initial",
        ],
    );
    for path in ["../../one", "../../two"] {
        git(
            root,
            &[
                "-C",
                "repos/main",
                "worktree",
                "add",
                "-q",
                "--detach",
                path,
                "HEAD",
            ],
        );
    }
    git(root, &["clone", "-q", "--local", "repos/main", "copy"]);
}

async fn start(root: &Path) -> RunningGateway {
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        ..Default::default()
    };
    Gateway::start(GatewayConfig::new(root.join("data"), config))
        .await
        .unwrap()
}

#[tokio::test]
async fn projects_for_cwd_checks_real_worktree_links_and_prefers_direct_owners() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    checkouts(&root);
    let gateway = start(&root).await;
    let shared = &gateway.shared;
    let client = peer(true);
    let owner = async |cwd: &Path| {
        let row = shared
            .dispatch("projects.for_cwd", &json!({"cwd":cwd}), &client)
            .await
            .unwrap();
        assert_eq!(row["cwd"], json!(cwd));
        row["project"]["id"].clone()
    };
    let main = root.join("repos/main");
    let one = root.join("one");
    let two = root.join("two");
    let nested = one.join("nested");
    fs::create_dir(&nested).unwrap();
    let wide = shared.library.add_project(&root.join("repos")).unwrap();
    assert_eq!(owner(&one).await, wide.id);
    let project = shared.library.add_project(&main).unwrap();
    assert_eq!(owner(&nested).await, project.id);
    assert_eq!(owner(&two).await, project.id);
    assert!(owner(&root.join("copy")).await.is_null());
    assert!(owner(Path::new("")).await.is_null());
    #[cfg(unix)]
    {
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&one, &alias).unwrap();
        assert_eq!(owner(&alias.join("nested")).await, project.id);
    }

    // A normal repository nested inside the linked checkout has its own identity.
    git(&root, &["init", "-q", "one/nested"]);
    assert!(owner(&nested).await.is_null());
    // A copied gitfile is stale even while the original worktree still exists.
    let stale = root.join("stale");
    fs::create_dir(&stale).unwrap();
    fs::copy(one.join(".git"), stale.join(".git")).unwrap();
    assert!(owner(&stale).await.is_null());
    let direct = shared.library.add_project(&one).unwrap();
    assert_eq!(owner(&one).await, direct.id);
    assert_eq!(owner(&nested).await, direct.id);
    assert_eq!(owner(&two).await, project.id);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn project_chats_keep_their_checkout_and_shell_directory_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    checkouts(&root);
    let gateway = start(&root).await;
    let primary = root.join("docs");
    fs::create_dir(&primary).unwrap();
    let main = root.join("repos/main");
    let project = gateway
        .shared
        .library
        .create_project_with_folders(&primary, None, false, std::slice::from_ref(&main))
        .unwrap();
    let local = peer(true);
    let create = async |client: &Peer, cwd: &Path| {
        let params = json!({"project_id":project.id, "source":"cli", "cwd":cwd});
        let row = gateway
            .shared
            .dispatch("session.create", &params, client)
            .await
            .unwrap();
        row["session_id"].as_str().unwrap().to_owned()
    };
    let nested = root.join("one/sub");
    fs::create_dir(&nested).unwrap();
    let mut expected = Vec::new();
    for cwd in [&nested, &root.join("two"), &main, &primary] {
        let id = create(&local, cwd).await;
        let live = gateway.shared.session(&id).await.unwrap();
        assert_eq!(live.engine.lock().await.workspace_root(), cwd);
        let settings = Settings::read(&gateway.shared.library.session_dir(&id).unwrap()).unwrap();
        assert!(settings.cwd_explicit);
        assert_eq!(settings.shell_policy.unwrap().cwd, *cwd);
        expected.push((id, cwd.clone()));
    }
    let remote = peer(false);
    for id in [
        create(&remote, &nested).await,
        create(&local, &root.join("copy")).await,
    ] {
        let live = gateway.shared.session(&id).await.unwrap();
        assert_eq!(live.engine.lock().await.workspace_root(), primary);
    }
    gateway
        .shared
        .library
        .set_primary(&project.id, &main)
        .unwrap();
    gateway.shutdown().await.unwrap();

    let reopened = start(&root).await;
    let client = peer(true);
    for (id, cwd) in expected {
        let params = json!({"session_id":id});
        let snapshot = reopened
            .shared
            .dispatch("session.resume", &params, &client)
            .await
            .unwrap();
        assert_eq!(snapshot["info"]["cwd"], json!(cwd));
        let live = reopened.shared.session(&id).await.unwrap();
        assert_eq!(live.engine.lock().await.workspace_root(), cwd);
        let saved = Settings::read(&reopened.shared.library.session_dir(&id).unwrap()).unwrap();
        assert_eq!(saved.shell_policy.unwrap().cwd, cwd);
    }
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn each_linked_chat_sends_only_its_own_instructions_to_the_model() {
    use axum::{Router, routing::post};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    checkouts(&root);
    let captured = Arc::new(std::sync::Mutex::new(Value::Null));
    let app = Router::new()
        .route("/v1/chat/completions", post(super::btw::btw_model))
        .with_state(captured.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let gateway = start(&root).await;
    let main = root.join("repos/main");
    let project = gateway.shared.library.add_project(&main).unwrap();
    fs::write(main.join("AGENTS.md"), "primary-only-phrase").unwrap();
    fs::write(root.join("one/AGENTS.md"), "first-only-phrase").unwrap();
    fs::write(root.join("two/AGENTS.md"), "second-only-phrase").unwrap();
    fs::write(root.join("two/CLAUDE.md"), "lower-priority-phrase").unwrap();
    let nested = root.join("one/nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("AGENTS.md"), "nested-only-phrase").unwrap();

    let local = peer(true);
    for (cwd, first) in [(nested, true), (root.join("two"), false)] {
        let params = json!({"project_id":project.id, "source":"cli", "cwd":cwd});
        let saved = gateway
            .shared
            .dispatch("session.create", &params, &local)
            .await
            .unwrap();
        let live = gateway
            .shared
            .session(saved["session_id"].as_str().unwrap())
            .await
            .unwrap();
        let (events, _receiver) = async_channel::unbounded();
        live.engine
            .lock()
            .await
            .turn(
                config.clone(),
                "Tell me the rules".into(),
                events,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let request = captured.lock().unwrap().take();
        let prompt = request["messages"].to_string();
        assert_eq!(prompt.contains("first-only-phrase"), first);
        assert_eq!(prompt.contains("nested-only-phrase"), first);
        assert_eq!(prompt.contains("second-only-phrase"), !first);
        assert!(!prompt.contains("primary-only-phrase"));
        assert!(!prompt.contains("lower-priority-phrase"));
    }
    gateway.shutdown().await.unwrap();
    server.abort();
}
