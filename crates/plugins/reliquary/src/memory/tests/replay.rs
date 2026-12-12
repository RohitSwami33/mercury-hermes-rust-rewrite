use super::*;

#[test]
fn rewinding_a_copied_chat_replays_the_same_head_and_keeps_only_the_surviving_message() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let library = mercury_library::Library::open(temp.path().join("profile"))?;
    let memory = crate::storage::open(&library, "default", true)?.unwrap();
    let (source, surviving) = copy_chat(&memory, &library);
    let (owner, instance) = memory.route(&source.binding)?;
    let scope = CopyScope::new(source.binding.profile_id.clone(), source.session_id.clone())?;
    let rewind = || memory.rewind_source(
        &source.binding, &source.session_id, "rewind-1", source.source_sha256,
        Some(&surviving), &Config::default(),
    );
    let head = rewind()?;
    assert_eq!(rewind()?, head);
    assert_ne!(head, source.source_sha256);
    assert_eq!(
        instance.read_hermes_copy_active_message_uids(owner, &scope, head, 0, 128)?,
        Some(vec![surviving]),
    );
    Ok(())
}

#[test]
fn committed_turn_replays_real_archive_receipt_under_frozen_project_and_principal() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("reliquary");
    fs::create_dir(&dir).unwrap();
    let general = Rel::create(tmp.path().join("general.rel")).unwrap();
    let project = Rel::create(tmp.path().join("project.rel")).unwrap();
    let phy = Phylactery::create(tmp.path().join("user.phy")).unwrap();
    let mut owners = serde_json::Map::new();
    for rel in [&general, &project] {
        owners.insert(
            rel.owner_id().to_string(),
            json!({"kind":"rel","path":rel.path()}),
        );
    }
    owners.insert(
        phy.owner_id().to_string(),
        json!({"kind":"phylactery","path":phy.path()}),
    );
    let topology = json!({"version":2,"profile_id":"default","principal_id":"owner",
        "main_rel":general.owner_id(),"active_phy":phy.owner_id(),
        "projects":{"example":{"rel_id":project.owner_id()}},"owners":owners});
    fs::write(
        dir.join("capture-enrollment-v1.json"),
        br#"{"version":1,"cutoff":1}"#,
    )
    .unwrap();
    fs::write(
        dir.join("topology-v1.json"),
        serde_json::to_vec(&topology).unwrap(),
    )
    .unwrap();
    assert!(legacy(tmp.path(), "other").is_err());
    let mem = legacy(tmp.path(), "default").unwrap().unwrap();
    assert!(mem.phy_perception_authority.is_none());
    let library = mercury_library::Library::open(tmp.path().join("library")).unwrap();
    let mut summary = library.create_session(None, Some("native")).unwrap();
    assert_eq!(
        mem.binding_for_new_session(&summary)
            .unwrap()
            .unwrap()
            .rel_id,
        general.owner_id().to_string()
    );
    summary.project_id = Some("example".to_owned());
    let binding = mem.binding_for_new_session(&summary).unwrap().unwrap();
    assert_eq!(binding.rel_id, project.owner_id().to_string());
    let turn = Turn { message_times: vec![],
        prompt: "remember this project".into(),
        entries: vec![Entry::Assistant {
            continuation: None,
            text: "confirmed".into(),
            calls: vec![],
        }],
        status: Status::Complete,
        model: "mock".into(),
        attachments: vec![],
        context: String::new(),
    };
    let capture =
        PendingMemoryCapture::new(&binding, &summary.id, "admission", 1, 0, 10, 11, &turn)
            .unwrap();
    let receipt = mem.stage(&capture, &turn, None).unwrap();
    let mut foreign = binding.clone();
    foreign.principal_id = "other".into();
    let denied =
        PendingMemoryCapture::new(&foreign, &summary.id, "admission", 1, 0, 10, 11, &turn)
            .unwrap();
    assert!(mem.stage(&denied, &turn, None).is_err());
    drop(mem);
    let reopened = legacy(tmp.path(), "default").unwrap().unwrap();
    assert_eq!(receipt, reopened.stage(&capture, &turn, None).unwrap());
    let (_, scoped) = reopened.route(&binding).unwrap();
    assert!(scoped.phylactery_info(phy.owner_id()).is_ok());
    let other = Gateway::new();
    let ungranted = other.mount_phylactery(&phy, false).unwrap();
    let (adapter, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "other",
        "different-profile-fixture-credential",
        [],
    )])
    .install(&other)
    .unwrap();
    let foreign = adapter
        .authenticate("different-profile-fixture-credential")
        .unwrap();
    assert!(foreign.phylactery_info(ungranted).is_err());

    library.set_archived(&summary.id, true).unwrap();
    assert!(library.pending_memory_deletions().unwrap().is_empty());
    assert_eq!(receipt, reopened.stage(&capture, &turn, None).unwrap());
    fs::write(
        summary.directory.join("gateway.json"),
        serde_json::to_vec(&serde_json::json!({"memory_binding": binding})).unwrap(),
    )
    .unwrap();
    library.delete_archived(&summary.id).unwrap();
    drop(reopened);
    let reopened = legacy(tmp.path(), "default").unwrap().unwrap();
    assert_eq!(
        library.pending_memory_deletions().unwrap(),
        [summary.id.clone()]
    );
    // The open import can delay acknowledgment while the explicit deletion fences capture.
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: String::new(),
        model: String::new(),
        api_key: String::new(),
    };
    reopened.terminal_source(&summary.id, &config).unwrap();
    assert!(reopened.stage(&capture, &turn, None).is_err());
    assert!(library.session(&summary.id).is_err());

    // A deletion made before the journal existed left a fence and no acknowledgment. It is
    // still withheld and still retried.
    struct NoJournal;
    impl MemorySources for NoJournal {
        fn check_session(&self, _: &str, _: &CaptureBinding) -> Result<()> {
            Ok(())
        }
        fn copied_source_change_pending(&self, _: &str) -> Result<bool> {
            Ok(false)
        }
    }
    let path = reopened.source_path(&summary.id).unwrap();
    let mut source: CopiedSource = read_state(File::open(&path).unwrap()).unwrap();
    source.terminal = true;
    source.tombstoned = false;
    save_state(&path, &source, true).unwrap();
    save_state(&path.with_extension("terminal"), &summary.id, true).unwrap();
    assert!(reopened.source_change_pending(&NoJournal, &summary.id).unwrap());
    assert_eq!(reopened.unfinished_removals().unwrap(), [summary.id.clone()]);
    source.tombstoned = true;
    save_state(&path, &source, true).unwrap();
    assert!(!reopened.source_change_pending(&NoJournal, &summary.id).unwrap());
    assert!(reopened.unfinished_removals().unwrap().is_empty());

    let retired = library
        .create_session(None, Some("archive before capture"))
        .unwrap();
    let preempted = PendingMemoryCapture::new(
        &reopened.binding_for_new_session(&retired).unwrap().unwrap(),
        &retired.id,
        "admission-before-archive",
        1,
        0,
        12,
        13,
        &turn,
    )
    .unwrap();
    reopened.terminal_source(&retired.id, &config).unwrap();
    assert!(reopened.stage(&preempted, &turn, None).is_err());

    summary.archived = true;
    assert!(
        reopened
            .binding_for_new_session(&summary)
            .unwrap()
            .is_none()
    );
    summary.archived = false;
    summary.created_at = "1970-01-01T00:00:00Z".into();
    assert!(
        reopened
            .binding_for_new_session(&summary)
            .unwrap()
            .is_none()
    );
}
