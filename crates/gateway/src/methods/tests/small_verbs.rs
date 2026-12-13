use super::*;

#[test]
fn small_verbs_machine_fact_parsers_read_proc_and_locale_text() {
    let cpuinfo = "model name\t: Example CPU 9000\nvendor_id\t: GenuineExample\n";
    assert_eq!(proc_field(cpuinfo, "model name").as_deref(), Some("Example CPU 9000"));
    assert_eq!(proc_field(cpuinfo, "vendor_id").as_deref(), Some("GenuineExample"));
    assert_eq!(proc_field(cpuinfo, "missing"), None);
    // 16 GiB of MemTotal rounds to 16.
    assert_eq!(meminfo_ram_gb("MemTotal:       16777216 kB\nMemFree: 1 kB\n"), Some(16));
    assert_eq!(meminfo_ram_gb("MemFree: 1 kB\n"), None);
    assert_eq!(locale_conf_value("LANG=\"en_US.UTF-8\"\n").as_deref(), Some("en-US"));
    assert_eq!(locale_conf_value("OTHER=x\n"), None);
    assert_eq!(apple_languages_first("(\n    \"de-DE\",\n    \"en-US\"\n)\n").as_deref(), Some("de-DE"));
    assert_eq!(apple_languages_first("()\n"), None);
}

#[tokio::test]
async fn small_verbs_machine_facts_reports_measured_host_and_refuses_params() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let facts = call("machine.facts", json!({})).await.unwrap();
    let os_family = facts["machine"]["os_family"].as_str().unwrap_or_default();
    assert!(!os_family.is_empty(), "{facts}");
    assert!(!facts["machine"]["native_arch"].as_str().unwrap_or_default().is_empty(), "{facts}");
    assert!(matches!(facts["machine_kind"].as_str(), Some("Mac" | "PC" | "computer" | "Spark")), "{facts}");
    assert!(facts["has_nvidia_gpu"].is_boolean(), "{facts}");
    assert!(facts["locale"].is_string() || facts["locale"].is_null(), "{facts}");
    // Unmeasured keys stay absent rather than guessed nulls inside `machine`.
    assert!(facts["machine"].get("full_name").is_none(), "{facts}");

    for params in [json!({"bogus": 1})] {
        let refused = call("machine.facts", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn small_verbs_project_facts_detects_workspace_and_refuses_malformed() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let root = dir.path().join("proj");
    let sub = root.join("src/nested");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join("package.json"), r#"{"scripts":{"test":"x","lint":"y","other":"z"}}"#).unwrap();
    fs::write(root.join("package-lock.json"), "{}").unwrap();
    fs::write(root.join("AGENTS.md"), "rules").unwrap();
    fs::write(root.join("Makefile"), "test:\n\techo t\nbuild:\n\techo b\n").unwrap();
    let facts = call("project.facts", json!({"cwd": sub})).await.unwrap()["facts"].clone();
    assert_eq!(facts["root"], fs::canonicalize(&root).unwrap().display().to_string());
    let manifests: Vec<&str> = facts["manifests"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(manifests.contains(&"package.json") && manifests.contains(&"Makefile"), "{manifests:?}");
    assert!(!manifests.contains(&"AGENTS.md"), "{manifests:?}");
    assert_eq!(facts["packageManagers"], json!(["npm"]));
    assert_eq!(facts["contextFiles"], json!(["AGENTS.md"]));
    let verify: Vec<&str> = facts["verifyCommands"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(verify.contains(&"npm run test") && verify.contains(&"npm run lint"), "{verify:?}");
    assert!(verify.contains(&"make test") && verify.contains(&"make build"), "{verify:?}");

    let outside = tempfile::tempdir().unwrap();
    let empty = outside.path().join("plain/sub");
    fs::create_dir_all(&empty).unwrap();
    let none = call("project.facts", json!({"cwd": empty})).await.unwrap();
    assert_eq!(none["facts"], Value::Null);

    for params in [json!({"cwd": 42}), json!({"bogus": "x"}), json!({"profile": 7})] {
        let refused = call("project.facts", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn small_verbs_paste_collapse_spills_file_and_refuses_empty() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let spilled = call("paste.collapse", json!({"text": "a\nb\nc"})).await.unwrap();
    assert_eq!(spilled["lines"], 3);
    let path = spilled["path"].as_str().unwrap();
    // Path components, not separators: Windows joins with backslashes.
    let spilled_path = std::path::Path::new(path);
    assert_eq!(spilled_path.parent().and_then(|parent| parent.file_name()).map(|name| name.to_string_lossy().into_owned()), Some("pastes".to_owned()), "{path}");
    assert!(spilled_path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("paste_")), "{path}");
    assert_eq!(fs::read_to_string(path).unwrap(), "a\nb\nc");
    assert!(spilled["placeholder"].as_str().unwrap().contains("[Pasted text #"), "{}", spilled["placeholder"]);
    assert!(spilled["placeholder"].as_str().unwrap().contains("3 lines"), "{}", spilled["placeholder"]);
    let again = call("paste.collapse", json!({"text": "x"})).await.unwrap();
    assert_eq!(again["lines"], 1);
    assert_ne!(again["path"], spilled["path"]);

    for params in [json!({}), json!({"text": ""}), json!({"text": null}), json!({"text": 42}), json!({"text": "x", "bogus": 1})] {
        let refused = call("paste.collapse", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    let oversize = call("paste.collapse", json!({"text": "x".repeat(MAX_PASTE_BYTES + 1)})).await.unwrap_err();
    assert_eq!(oversize.code, -32602, "{oversize:?}");
    assert!(oversize.message.contains("paste too large"), "{}", oversize.message);
    gateway.shutdown().await.unwrap();
}

#[test]
fn small_verbs_paste_write_never_overwrites_an_existing_name() {
    let dir = tempfile::tempdir().unwrap();
    // Simulate a restarted process whose counter and first tag land on
    // the name an earlier paste already took that day: the write must
    // retry under the next name, never truncate the earlier paste.
    let taken = paste_candidate(dir.path(), "20260101", 1, 4242, 0xabcu64);
    fs::write(&taken, "sentinel").unwrap();
    let mut tags = [0xabcu64, 0xdefu64].into_iter();
    let written = write_paste_file(dir.path(), "fresh paste", 1, 4242, "20260101", || tags.next().unwrap()).unwrap();
    assert_ne!(written, taken);
    assert_eq!(fs::read_to_string(&taken).unwrap(), "sentinel");
    assert_eq!(fs::read_to_string(&written).unwrap(), "fresh paste");
}

#[cfg(unix)]
#[test]
fn small_verbs_probe_timeout_kills_a_sleeping_command() {
    let started = std::time::Instant::now();
    assert_eq!(run_probe_with_timeout("sleep", &["5"], std::time::Duration::from_millis(100)), None);
    assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    assert_eq!(
        run_probe_with_timeout("echo", &["hello"], std::time::Duration::from_secs(2)).as_deref(),
        Some("hello")
    );
    assert_eq!(
        run_probe_with_timeout("/definitely/not/a/probe", &[], std::time::Duration::from_secs(1)),
        None
    );
}

#[test]
fn small_verbs_machine_facts_cache_reuses_within_ttl() {
    let mut cache = None;
    let mut calls = 0usize;
    let start = std::time::Instant::now();
    let first = machine_facts_cached(&mut cache, start, || {
        calls += 1;
        json!({"calls": calls})
    });
    let second = machine_facts_cached(&mut cache, start + std::time::Duration::from_secs(30), || {
        calls += 1;
        json!({"calls": calls})
    });
    assert_eq!(first, second);
    assert_eq!(calls, 1, "a call inside the TTL reuses the measured answer");
    let third = machine_facts_cached(
        &mut cache,
        start + MACHINE_FACTS_TTL + std::time::Duration::from_secs(1),
        || {
            calls += 1;
            json!({"calls": calls})
        },
    );
    assert_eq!(calls, 2, "a call past the TTL measures again");
    assert_ne!(second, third);
}

#[test]
fn small_verbs_project_root_caps_the_git_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(root.join(".git")).unwrap();
    let shallow = root.join("src");
    fs::create_dir_all(&shallow).unwrap();
    assert_eq!(project_root_for(&shallow), Some(fs::canonicalize(&root).unwrap()));
    // Eight levels below the repo root: the `.git` ancestor sits above
    // the seven-level cap, so the walk answers facts-less instead of
    // climbing unbounded.
    let mut deep = root.clone();
    for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
        deep = deep.join(name);
    }
    fs::create_dir_all(&deep).unwrap();
    assert_eq!(project_root_for(&deep), None);
    assert_eq!(project_facts_for(&deep), None);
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
