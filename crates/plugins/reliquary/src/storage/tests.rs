use super::*;
use mercury_engine::memory_capture::CaptureBinding;
use serde_json::{Value, json};
use std::{sync::mpsc, thread, time::Duration};

#[test]
fn persistent_native_profiles_keep_distinct_rel_ids_when_sharing_owners_and_renaming() {
    use mercury_library::memory_plugin::MemoryStore;
    use reliquary_memory::{
        EgoContextOptions, EgoIdentityPolicy, EgoScope, Gateway, HostCredentialBinding, OwnerGrant,
        RelDependencyScope, TrustedHostAdmission,
    };

    let temp = tempfile::tempdir().unwrap();
    let catalog = Library::open(temp.path().join("profiles-root")).unwrap();
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let shared = Rel::create(temp.path().join("shared.rel")).unwrap();
    let private = Phylactery::create(temp.path().join("shared.phy")).unwrap();
    let phy = private.owner_id();
    let project_rel = shared.owner_id();
    let token = "mercury-project-fixture-000000000000";
    {
        let gateway = Gateway::new();
        gateway.mount_rel(&shared, true).unwrap();
        let (auth, _control) = TrustedHostAdmission::new([HostCredentialBinding::new(
            "publisher",
            token,
            [OwnerGrant::OperateRel(project_rel)],
        )])
        .install(&gateway)
        .unwrap();
        auth.authenticate(token)
            .unwrap()
            .pin_anchor(
                EgoScope::Rel(project_rel),
                "Shared project pin".into(),
                None,
            )
            .unwrap();
    }
    let ordinary = Library::open(catalog.create_profile("ordinary").unwrap().path).unwrap();
    let write_settings = |library: &Library, persistent, project: Option<&Project>| {
        let mut settings = ProfileSettings {
            memory_ego_enabled: true,
            memory_persistent_agent: persistent,
            memory_shared_phylactery: Some(private.path().to_path_buf()),
            ..ProfileSettings::default()
        };
        if let Some(project) = project {
            settings
                .memory_shared_project_rels
                .insert(project.id.clone(), shared.path().to_path_buf());
        }
        fs::write(
            library.root().join("agent-settings.json"),
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
    };
    write_settings(&ordinary, false, None);
    let ordinary = open(&ordinary, "ordinary", true).unwrap().unwrap();
    let editor = ordinary.ego_authority.as_ref().unwrap();
    let identity = editor
        .create_ego_identity(
            phy,
            "Saved identity".into(),
            "Only ordinary assistants receive this Identity.".into(),
        )
        .unwrap();
    editor
        .select_ego_identity(phy, 0, Some((identity.id, identity.revision)))
        .unwrap();
    assert_eq!(
        editor
            .ego_context(None, phy, "", None, 500, str::len)
            .unwrap()
            .identity,
        Some(identity.text.clone())
    );

    let agent = |name| {
        let library = Library::open(catalog.create_profile(name).unwrap().path).unwrap();
        let project = library.add_project(&workspace).unwrap();
        write_settings(&library, true, Some(&project));
        let memory = open(&library, name, true).unwrap().unwrap();
        let session = library.create_session(Some(&project.id), None).unwrap();
        let binding = memory.binding_for_new_session(&session).unwrap().unwrap();
        (library, project, memory, binding)
    };
    let (a_home, project, a, binding) = agent("agent-a");
    let (_, _, b, other) = agent("agent-b");
    assert_ne!(binding.rel_id, other.rel_id);
    assert_ne!(binding.profile_id, other.profile_id);
    for (memory, bound, text) in [(&a, &binding, "Agent A pin"), (&b, &other, "Agent B pin")] {
        let (owner, instance) = memory.route(bound).unwrap();
        assert_ne!(owner, project_rel);
        assert_eq!(bound.phy_id, phy.to_string());
        instance
            .pin_anchor(EgoScope::Rel(owner), text.into(), None)
            .unwrap();
        let scope = memory.knowledge_scope(Some(bound));
        assert_eq!(scope, RelDependencyScope::Project(project_rel));
        let result = memory
            .ego_authority
            .as_ref()
            .unwrap()
            .ego_context_with_options(
                Some(owner),
                phy,
                "",
                None,
                EgoContextOptions {
                    budget: 400,
                    identity: EgoIdentityPolicy::Exclude,
                    dependencies: scope,
                },
                str::len,
            )
            .unwrap();
        assert_eq!(result.identity, None);
        assert!(result.standing_context.contains(text));
        assert!(result.standing_context.contains("Shared project pin"));
        assert!(!result.standing_context.contains(&identity.text));
    }
    assert!(a.route(&other).is_err());
    let no_project = a_home.create_session(None, None).unwrap();
    let unscoped = a.binding_for_new_session(&no_project).unwrap().unwrap();
    assert_eq!(unscoped.rel_id, binding.rel_id);
    assert_eq!(
        a.knowledge_scope(Some(&unscoped)),
        RelDependencyScope::PrimaryOnly
    );
    let (owner, _) = a.route(&unscoped).unwrap();
    let personal = a.ego_authority.as_ref().unwrap().ego_context_with_options(
        Some(owner),
        phy,
        "",
        None,
        EgoContextOptions {
            budget: 400,
            identity: EgoIdentityPolicy::Exclude,
            dependencies: a.knowledge_scope(Some(&unscoped)),
        },
        str::len,
    ).unwrap();
    assert!(personal.standing_context.contains("Agent A pin"));
    assert!(!personal.standing_context.contains("Shared project pin"));
    assert!(!personal.standing_context.contains("Agent B pin"));
    drop(a);
    rename_profile(&catalog, "agent-a", "agent-renamed").unwrap();
    let renamed = Library::open(catalog.profile_path("agent-renamed").unwrap()).unwrap();
    write_settings(&renamed, false, None);
    let reopened = open(&renamed, "agent-renamed", true).unwrap().unwrap();
    assert!(reopened.persistent_agent);
    assert_eq!(
        reopened.route(&binding).unwrap().0.to_string(),
        binding.rel_id
    );
    let location = Location::load(renamed.root()).unwrap().unwrap();
    let topology = Topology::read(&location.profile_directory()).unwrap();
    assert_eq!(
        reopened.knowledge_scope(Some(&binding)),
        RelDependencyScope::Project(topology.projects[&project.id].rel_id)
    );

    let cloned = Library::open(catalog.create_profile("agent-clone").unwrap().path).unwrap();
    ensure_directory(&cloned.root().join("plugin-data")).unwrap();
    fs::copy(location_path(renamed.root()), location_path(cloned.root())).unwrap();
    write_settings(&cloned, true, None);
    let clone = open(&cloned, "agent-clone", true).unwrap().unwrap();
    let session = cloned.create_session(None, None).unwrap();
    let cloned_binding = clone.binding_for_new_session(&session).unwrap().unwrap();
    assert_ne!(cloned_binding.profile_id, binding.profile_id);
    assert_ne!(cloned_binding.rel_id, binding.rel_id);
    assert_eq!(cloned_binding.phy_id, binding.phy_id);
}

fn legacy_profile(temp: &Path) -> (Library, PathBuf, OwnerId, OwnerId, OwnerId) {
    let catalog = Library::open(temp.join("data")).unwrap();
    let profile = catalog.create_profile("work").unwrap();
    let directory = profile.path.join("reliquary");
    fs::create_dir_all(&directory).unwrap();
    let general = Rel::create(directory.join("general.rel")).unwrap();
    let project = Rel::create(directory.join("project.rel")).unwrap();
    let phy = Phylactery::create(directory.join("work.phy")).unwrap();
    let external_path = temp.join("external.rel");
    let external = Rel::create(&external_path).unwrap();
    let general_path = general.path().to_str().unwrap();
    let general_path = general_path.strip_prefix(r"\\?\").unwrap_or(general_path);
    let owners = json!({
        general.owner_id().to_string(): {"kind":"rel", "path":general_path},
        project.owner_id().to_string(): {"kind":"rel", "path":project.path()},
        phy.owner_id().to_string(): {"kind":"phylactery", "path":phy.path()},
        external.owner_id().to_string(): {"kind":"rel", "path":external_path},
    });
    // This is the pre-managed v2 topology: profile IDs and absolute owner paths
    // are established before any `reliquary-storage.json` locator exists.
    let topology = json!({
        "version": 2,
        "profile_id": "work",
        "principal_id": "legacy-principal",
        "main_rel": general.owner_id(),
        "active_phy": phy.owner_id(),
        "projects": {"project-id": {"rel_id": project.owner_id()}},
        "owners": owners,
    });
    fs::write(
        directory.join(TOPOLOGY),
        serde_json::to_vec(&topology).unwrap(),
    )
    .unwrap();
    fs::write(
        directory.join(ENROLLMENT),
        serde_json::to_vec(&Enrollment {
            version: 1,
            cutoff: now(),
        })
        .unwrap(),
    )
    .unwrap();
    (
        catalog,
        profile.path,
        general.owner_id(),
        project.owner_id(),
        phy.owner_id(),
    )
}

#[test]
fn root_migration_preserves_managed_identity_and_legacy_owner_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (catalog, work, general, _, _) = legacy_profile(temp.path());
    let old = catalog.root().canonicalize()?;
    let new = temp.path().canonicalize()?.join("new");
    let managed = provision(&old, "default", &data_root(&old))?;
    fs::rename(&old, &new)?;
    assert!(relocate_native_profile(&new, &new, &new).is_err());
    relocate_native_profile(&new, &old, &new)?;
    let moved = Location::load(&new)?.unwrap();
    assert_eq!(moved.id, managed.id);
    assert_eq!(moved.home, new);
    assert_eq!(moved.root, data_root(&new));
    assert!(registered_capture_owner(&new, None)?.is_some());
    let profile = new.join("profiles/work");
    relocate_native_profile(&profile, &work, &profile)?;
    let topology = Topology::load(&profile.join("reliquary"), "work", false)?;
    assert_eq!(topology.owners[&general].path, profile.join("reliquary/general.rel"));
    assert!(topology.owners.values().any(|o| o.path.ends_with("external.rel") && !o.path.starts_with(&new)));
    Ok(())
}

fn legacy_topology(home: &Path) -> Value {
    serde_json::from_slice(&fs::read(home.join("reliquary").join(TOPOLOGY)).unwrap()).unwrap()
}

fn assert_legacy_binding(memory: &EmbeddedMemory, general: OwnerId, phy: OwnerId) {
    let binding = CaptureBinding {
        profile_id: "work".into(),
        principal_id: "legacy-principal".into(),
        project_id: None,
        rel_id: general.to_string(),
        phy_id: phy.to_string(),
    };
    assert_eq!(memory.route(&binding).unwrap().0, general);
}

#[test]
fn renaming_pre_managed_profile_rebases_only_profile_owned_paths() {
    let temp = tempfile::tempdir().unwrap();
    let (catalog, old_home, general, project, phy) = legacy_profile(temp.path());
    let external_path = temp.path().join("external.rel");
    let external_id = Rel::open(&external_path).unwrap().owner_id();
    let old_topology = legacy_topology(&old_home);

    assert_eq!(rename_profile(&catalog, "work", "office").unwrap(), None);

    let new_home = catalog.profile_path("office").unwrap();
    assert!(!old_home.exists());
    let topology = legacy_topology(&new_home);
    for field in ["profile_id", "principal_id", "main_rel", "active_phy"] {
        assert_eq!(topology[field], old_topology[field], "{field} changed");
    }
    assert_eq!(topology["profile_id"], "work");
    assert_eq!(
        topology["owners"][general.to_string()]["path"],
        new_home
            .join("reliquary/general.rel")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        topology["owners"][project.to_string()]["path"],
        new_home
            .join("reliquary/project.rel")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        topology["owners"][phy.to_string()]["path"],
        new_home
            .join("reliquary/work.phy")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        topology["owners"][external_id.to_string()]["path"],
        external_path.to_string_lossy().as_ref()
    );

    let library = Library::open(&new_home).unwrap();
    let adjacent = temp.path().join("unused-adjacent");
    let memory = open_at(&library, "office", false, &adjacent)
        .unwrap()
        .unwrap();
    assert_legacy_binding(&memory, general, phy);
    assert_eq!(Rel::open(&external_path).unwrap().owner_id(), external_id);
}

#[test]
fn opening_renamed_legacy_profile_recovers_interrupted_path_rewrite() {
    let temp = tempfile::tempdir().unwrap();
    let (catalog, old_home, general, _project, phy) = legacy_profile(temp.path());
    let directory = old_home.join("reliquary");
    let intent = LegacyRelocation {
        version: 1,
        profile_id: "work".into(),
        current_name: "work".into(),
        pending: Some(LegacyProfileMove {
            from_home: old_home.clone(),
            to_home: catalog.profile_path("office").unwrap(),
            to_name: "office".into(),
        }),
    };
    save_state(&legacy_relocation_path(&directory), &intent, false).unwrap();
    catalog.rename_profile("work", "office").unwrap();

    let new_home = catalog.profile_path("office").unwrap();
    let library = Library::open(&new_home).unwrap();
    let memory = open_at(
        &library,
        "office",
        false,
        &temp.path().join("unused-adjacent"),
    )
    .unwrap()
    .unwrap();
    assert_legacy_binding(&memory, general, phy);
    let topology = legacy_topology(&new_home);
    assert_eq!(topology["profile_id"], "work");
    assert_eq!(
        topology["owners"][general.to_string()]["path"],
        new_home
            .join("reliquary/general.rel")
            .to_string_lossy()
            .as_ref()
    );
    let relocation = load_legacy_relocation(&new_home.join("reliquary"))
        .unwrap()
        .unwrap();
    assert_eq!(relocation.current_name, "office");
    assert!(relocation.pending.is_none());
}

#[test]
fn legacy_open_waits_for_parent_rename_fence_before_recovering_intent() {
    let temp = tempfile::tempdir().unwrap();
    let (catalog, old_home, _general, _project, _phy) = legacy_profile(temp.path());
    let directory = old_home.join("reliquary");
    let intent = LegacyRelocation {
        version: 1,
        profile_id: "work".into(),
        current_name: "work".into(),
        pending: Some(LegacyProfileMove {
            from_home: old_home.clone(),
            to_home: catalog.profile_path("office").unwrap(),
            to_name: "office".into(),
        }),
    };
    save_state(&legacy_relocation_path(&directory), &intent, false).unwrap();
    let fence = legacy_rename_lock(&old_home).unwrap().unwrap();
    let (send, receive) = mpsc::channel();
    let home = old_home.clone();
    let adjacent = temp.path().join("unused-adjacent");
    let open = thread::spawn(move || {
        let library = Library::open(&home).unwrap();
        let opened = open_at(&library, "work", false, &adjacent)
            .unwrap()
            .is_some();
        send.send(opened).unwrap();
    });

    assert!(receive.recv_timeout(Duration::from_millis(100)).is_err());
    drop(fence);
    assert!(receive.recv_timeout(Duration::from_secs(5)).unwrap());
    open.join().unwrap();
    let relocation = load_legacy_relocation(&directory).unwrap().unwrap();
    assert!(relocation.pending.is_none());
}

#[test]
fn same_names_get_distinct_owners_and_paths() {
    let temp = tempfile::tempdir().unwrap();
    let a = Library::open(temp.path().join("a")).unwrap();
    let b = Library::open(temp.path().join("b")).unwrap();
    let root = temp.path().join("reliquary");
    let first = temp.path().join("one").join("Design");
    let second = temp.path().join("two").join("Design");
    for project in [&first, &second] {
        fs::create_dir_all(project).unwrap();
    }
    let one = a.add_project(&first).unwrap();
    let two = a.add_project(&second).unwrap();
    assert!(open_at(&a, "default", false, &root).unwrap().is_none());
    let a_memory = open_at(&a, "default", true, &root).unwrap().unwrap();
    let b_memory = open_at(&b, "default", true, &root).unwrap().unwrap();
    let location = Location::load(a.root()).unwrap().unwrap();
    let other = Location::load(b.root()).unwrap().unwrap();
    assert_ne!(location.id, other.id);
    assert_ne!(location.folder, other.folder);
    let directory = location.profile_directory();
    let topology = Topology::load(&directory, &location.profile_id(), true).unwrap();
    let one_id = topology.projects[&one.id].rel_id;
    let two_id = topology.projects[&two.id].rel_id;
    assert_ne!(one_id, two_id);
    assert_eq!(
        topology.owners[&one_id].path,
        Path::new("projects/Design.rel")
    );
    assert_ne!(topology.owners[&one_id].path, topology.owners[&two_id].path);
    let foreign = Topology::load(&other.profile_directory(), &other.profile_id(), true).unwrap();
    assert_ne!(topology.main_rel, foreign.main_rel);
    assert_ne!(topology.active_phy, foreign.active_phy);
    drop((a_memory, b_memory));

    let copied = Library::open(temp.path().join("copied")).unwrap();
    ensure_directory(&copied.root().join("plugin-data")).unwrap();
    fs::copy(location_path(a.root()), location_path(copied.root())).unwrap();
    assert!(open_at(&copied, "default", false, &root).unwrap().is_none());
    drop(open_at(&copied, "default", true, &root).unwrap().unwrap());
    let copy = Location::load(copied.root()).unwrap().unwrap();
    assert_ne!(location.id, copy.id);
    assert_ne!(location.folder, copy.folder);
    assert_eq!(Location::load(a.root()).unwrap().unwrap().id, location.id);
}

#[test]
fn resumes_renames_between_the_file_move_and_registry_commit() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Library::open(temp.path().join("profiles-root")).unwrap();
    let profile = catalog.create_profile("work").unwrap();
    let library = Library::open(profile.path).unwrap();
    let folder = temp.path().join("Design");
    fs::create_dir(&folder).unwrap();
    let project = library.add_project(&folder).unwrap();
    let root = temp.path().join("reliquary");

    // Recover a profile which published its enrollment intent before the plug-in opened.
    let mut location = provision(library.root(), "work", &root).unwrap();
    let staging = ".enroll-recovery".to_owned();
    fs::rename(location.profile_directory(), location.root.join(&staging)).unwrap();
    location.staging_folder = Some(staging);
    save_state(&location_path(library.root()), &location, true).unwrap();
    drop(open_at(&library, "work", false, &root).unwrap().unwrap());
    location = Location::load(library.root()).unwrap().unwrap();
    assert!(location.staging_folder.is_none());
    let directory = location.profile_directory();
    let mut topology = Topology::load(&directory, &location.profile_id(), true).unwrap();
    let id = topology.projects[&project.id].rel_id;
    let owner = topology.owners.get_mut(&id).unwrap();
    let new = PathBuf::from("projects").join("_AUX.rel");
    owner.pending_path = Some(new.clone());
    fs::rename(directory.join(&owner.path), directory.join(&new)).unwrap();
    save_state(&directory.join(TOPOLOGY), &topology, true).unwrap();
    library.rename_project(&project.id, "AUX").unwrap();

    let new_home = catalog.profile_path("office").unwrap();
    location.rename = Some(ProfileRename {
        home: new_home.clone(),
        folder: "office".into(),
    });
    save_state(&location_path(library.root()), &location, true).unwrap();
    catalog.rename_profile("work", "office").unwrap();
    fs::rename(directory, location.root.join("office")).unwrap();

    let office = Library::open(new_home).unwrap();
    drop(open_at(&office, "office", false, &root).unwrap().unwrap());
    let directory = root.join("office");
    assert_eq!(Rel::open(directory.join(new)).unwrap().owner_id(), id);
    assert_eq!(
        Phylactery::open(directory.join("office.phy"))
            .unwrap()
            .owner_id(),
        topology.active_phy
    );
    let resumed = Topology::load(
        &fs::canonicalize(directory).unwrap(),
        &location.profile_id(),
        true,
    )
    .unwrap();
    assert!(resumed.owners[&id].pending_path.is_none());
}

#[test]
fn profile_deletion_resumes_after_detach_and_partial_purge() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Library::open(temp.path()).unwrap();

    for (name, progress) in [
        ("detaching", deletion::Progress::Detach),
        ("purging", deletion::Progress::Purge),
    ] {
        let profile = Library::open(catalog.create_profile(name).unwrap().path).unwrap();
        drop(open(&profile, name, true).unwrap().unwrap());
        let home = profile.root();
        let mut location = Location::load(home).unwrap().unwrap();
        let detached = location
            .root
            .join(format!(".delete-{}", location.profile_id()));
        fs::rename(location.profile_directory(), &detached).unwrap();
        location.deletion = Some(progress);
        save_state(&location_path(home), &location, true).unwrap();
        if progress == deletion::Progress::Purge {
            fs::remove_file(detached.join(TOPOLOGY)).unwrap();
        }

        assert!(open(&profile, name, true).is_err());
        purge_profile_data(home, name).unwrap();
        purge_profile_data(home, name).unwrap();
        assert!(!detached.exists());
        assert!(location_path(home).is_file());
    }
}

#[test]
fn profile_deletion_recovers_a_move_lost_after_purge_was_recorded() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Library::open(temp.path()).unwrap();
    let profile = Library::open(catalog.create_profile("work").unwrap().path).unwrap();
    drop(open(&profile, "work", true).unwrap().unwrap());
    let home = profile.root();
    let mut location = Location::load(home).unwrap().unwrap();
    let directory = location.profile_directory();
    location.deletion = Some(deletion::Progress::Purge);
    save_state(&location_path(home), &location, true).unwrap();

    purge_profile_data(home, "work").unwrap();
    assert!(!directory.exists());

    let replacement = Library::open(catalog.create_profile("replacement").unwrap().path).unwrap();
    drop(open(&replacement, "work", true).unwrap().unwrap());
    let replacement_location = Location::load(replacement.root()).unwrap().unwrap();
    assert_eq!(replacement_location.profile_directory(), directory);
    purge_profile_data(home, "work").unwrap();
    assert!(directory.join("general.rel").is_file());
}

#[test]
fn profile_deletion_requires_the_registered_identity_and_respects_a_mount() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Library::open(temp.path()).unwrap();
    let original = Library::open(catalog.create_profile("original").unwrap().path).unwrap();
    let mounted = open(&original, "original", true).unwrap().unwrap();
    let mut location = Location::load(original.root()).unwrap().unwrap();
    let directory = location.profile_directory();

    assert!(purge_profile_data(original.root(), "original").is_err());
    assert!(directory.join("general.rel").is_file());
    drop(mounted);

    let imported = Library::open(catalog.create_profile("imported").unwrap().path).unwrap();
    ensure_directory(&imported.root().join("plugin-data")).unwrap();
    fs::copy(
        location_path(original.root()),
        location_path(imported.root()),
    )
    .unwrap();
    purge_profile_data(imported.root(), "imported").unwrap();
    assert!(directory.join("general.rel").is_file());

    let original_id = location.id;
    location.id = Uuid::new_v4();
    save_state(&location_path(original.root()), &location, true).unwrap();
    assert!(purge_profile_data(original.root(), "original").is_err());
    assert!(directory.join("general.rel").is_file());

    location.id = original_id;
    save_state(&location_path(original.root()), &location, true).unwrap();
    purge_profile_data(original.root(), "original").unwrap();
    assert!(!directory.exists());
}

fn mock_ego_chat(count: usize) -> (mercury_engine::Config, std::thread::JoinHandle<Vec<Value>>) {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}/v1", socket.local_addr().unwrap());
    let requests = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for _ in 0..count {
            let (mut tcp, _) = socket.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut reader = BufReader::new(tcp.try_clone().unwrap());
            let mut size = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = value.trim().parse::<usize>().ok();
                }
            }
            let mut body = vec![0; size.unwrap()];
            reader.read_exact(&mut body).unwrap();
            requests.push(serde_json::from_slice::<Value>(&body).unwrap());
            let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Fixture reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            write!(tcp, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len()).unwrap();
        }
        requests
    });

    let config = mercury_engine::Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: origin,
        model: "fixture".into(),
        api_key: String::new(),
    };
    (config, requests)
}

#[tokio::test]
async fn native_request_renders_approved_profile_identity_and_pins_once() {
    check_native_ego_request(false).await;
}

#[tokio::test]
async fn native_request_keeps_the_persistent_agent_persona_with_pins() {
    check_native_ego_request(true).await;
}

async fn check_native_ego_request(persistent_agent: bool) {
    use mercury_engine::{
        CancellationToken, Session, Status,
        native_ego::{PinPriority, PinRequest, PinScope},
        settings::ProfileSettings,
    };
    use mercury_library::memory_plugin::{MemorySources, MemoryStore};
    use std::sync::Arc;

    struct Sources(CaptureBinding);
    impl MemorySources for Sources {
        fn check_session(&self, _: &str, binding: &CaptureBinding) -> Result<()> {
            ensure!(*binding == self.0, "wrong fixture session");
            Ok(())
        }
        fn copied_source_change_pending(&self, _: &str) -> Result<bool> {
            Ok(false)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let (_, home, general, _, phy) = legacy_profile(temp.path());
    let library = Library::open(home.clone()).unwrap();
    let options = json!({
        "memory_provider":"reliquary","memory_ego_enabled":true,"timezone":"UTC",
        "memory_persistent_agent":persistent_agent,
        "mcp_tools":false,"clock_tools":false,"terminal_tools":false,"file_tools":false,"skill_tools":false,
    });
    ProfileSettings::update(&library, options.as_object().unwrap()).unwrap();
    fs::write(home.join("SOUL.md"), "Mercury fallback persona.").unwrap();
    let notes = home.join("memories");
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join("MEMORY.md"), "Legacy Mercury memory sentinel.").unwrap();
    fs::write(notes.join("USER.md"), "Legacy Mercury user sentinel.").unwrap();

    let memory = Arc::new(open(&library, "work", false).unwrap().unwrap());
    assert_eq!(memory.persistent_agent, persistent_agent);
    if persistent_agent {
        // The durable topology remains an agent even if the current toggle is off.
        ProfileSettings::update(
            &library,
            json!({"memory_persistent_agent":false}).as_object().unwrap(),
        )
        .unwrap();
        assert!(!ProfileSettings::load(&home).unwrap().memory_persistent_agent);
    }
    let binding = CaptureBinding {
        profile_id: "work".into(),
        principal_id: "legacy-principal".into(),
        project_id: None,
        rel_id: general.to_string(),
        phy_id: phy.to_string(),
    };
    let ego = memory
        .ego(
            Arc::new(Sources(binding.clone())),
            "fixture".into(),
            Some(binding),
        )
        .unwrap()
        .unwrap();
    ego.pin(PinRequest::PinAnchor {
        scope: PinScope::Phy,
        text: "Profile pin alpha sentinel.".into(),
        priority: None,
    })
    .unwrap();
    let pin = ego
        .pin(PinRequest::PinAnchor {
            scope: PinScope::Rel,
            text: "Project pin beta sentinel.".into(),
            priority: Some(PinPriority::Low),
        })
        .unwrap();
    let pin = &pin["pin"];
    let raised = ego
        .pin(PinRequest::ModifyAnchor {
            scope: PinScope::Rel,
            id: pin["id"].as_str().unwrap().into(),
            revision: pin["revision"].as_u64().unwrap(),
            text: None,
            priority: Some(PinPriority::Raise),
        })
        .unwrap();
    assert_eq!(raised["pin"]["text"], "Project pin beta sentinel.");
    assert_eq!(raised["pin"]["priority"], "normal");

    let draft = "Exact approved Mercury persona.\nIts second line remains verbatim.";
    let pending = ego.prepare_identity(draft.into()).unwrap();
    assert_eq!(pending.review["text"], draft);
    assert!(ego.identity().unwrap().is_none());

    let (config, requests) = mock_ego_chat(3);
    let mut session =
        Session::open_for_profile_with_enrollment(&temp.path().join("chat"), None, &home, true)
            .unwrap();
    let (events, _received) = async_channel::unbounded();
    session.set_native_ego(Some(ego.clone()));
    session
        .turn(
            config.clone(),
            "Before approval.".into(),
            events.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        session.history().turns.last().unwrap().status,
        Status::Complete
    );
    (pending.apply)().unwrap();
    assert_eq!(ego.identity().unwrap().as_deref(), Some(draft));
    session.set_native_ego(Some(ego.clone()));
    session
        .turn(
            config.clone(),
            "After approval.".into(),
            events.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        session.history().turns.last().unwrap().status,
        Status::Complete
    );

    assert!(session.writer().clear_prompt_snapshots().unwrap());
    session.set_native_ego(Some(ego.clone()));
    session
        .turn(
            config,
            "After refresh.".into(),
            events,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        session.history().turns.last().unwrap().status,
        Status::Complete
    );

    let requests = requests.join().unwrap();
    let prompt = |index: usize| requests[index]["messages"][0]["content"].as_str().unwrap();
    assert!(prompt(0).contains("Mercury fallback persona."));
    assert!(!prompt(0).contains(draft));
    assert_eq!(prompt(1), prompt(0), "approval alone must not replace the pinned prompt");
    assert!(!prompt(1).contains(draft));
    if persistent_agent {
        assert!(prompt(2).contains("Mercury fallback persona."));
        assert!(!prompt(2).contains(draft));
    } else {
        assert!(!prompt(2).contains("Mercury fallback persona."));
        assert_eq!(prompt(2).matches(draft).count(), 1);
        assert!(prompt(2).find(draft).unwrap() < prompt(2).find("User timezone: UTC.").unwrap());
    }
    for index in 0..3 {
        assert!(prompt(index).contains("You are Mercury, a helpful desktop agent."));
        assert!(!prompt(index).contains("Legacy Mercury memory sentinel."));
        assert!(!prompt(index).contains("Legacy Mercury user sentinel."));
        let messages = requests[index]["messages"].as_array().unwrap();
        let current = messages.last().unwrap();
        assert_eq!(current["role"], "user");
        let current_text = current["content"].as_str().unwrap();
        for marker in ["Profile pin alpha sentinel.", "Project pin beta sentinel."] {
            assert!(!prompt(index).contains(marker));
            assert_eq!(current_text.matches(marker).count(), 1);
        }
    }
    let second = requests[1]["messages"].as_array().unwrap();
    assert_eq!(second[1]["content"], "Before approval.");
    assert_eq!(second[2]["content"], "Fixture reply");
    assert!(second[3]["content"].as_str().unwrap().starts_with("After approval."));
    let third = requests[2]["messages"].as_array().unwrap();
    assert_eq!(third[1]["content"], "Before approval.");
    assert_eq!(third[2]["content"], "Fixture reply");
    assert_eq!(third[3]["content"], "After approval.");
    assert_eq!(third[4]["content"], "Fixture reply");
    assert!(third[5]["content"].as_str().unwrap().starts_with("After refresh."));
    for name in ["list_pins", "pin_anchor", "modify_anchor", "delete_anchor"] {
        assert_eq!(
            requests[1]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["function"]["name"] == name)
                .count(),
            1
        );
    }

    let pending = ego.prepare_identity("Identity awaiting review.".into()).unwrap();
    let directory = home.join("reliquary");
    let replacement = Phylactery::create(directory.join("replacement.phy")).unwrap();
    let mut topology = legacy_topology(&home);
    topology["active_phy"] = json!(replacement.owner_id());
    topology["owners"][replacement.owner_id().to_string()] =
        json!({"kind":"phylactery","path":replacement.path()});
    save_state(&directory.join(TOPOLOGY), &topology, true).unwrap();

    assert!((pending.apply)().is_err());
    assert!(ego.context("current preferences", 4096).is_err());
    assert!(ego.identity().is_err());
    assert!(ego.pin(PinRequest::ListPins { scope: PinScope::Phy }).is_err());
}

// The archive side (the export leaves out the locator) is tested in mercury-library. Here the
// restore is copied by hand: this binary holds container file locks, and a child process forked
// by tar would keep a just-released lock alive long enough to fail another test's reopen.
#[test]
fn restoring_an_export_at_the_same_path_enrolls_independent_memory_owners() {
    fn copy_without_locator(from: &Path, to: &Path, locator: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let (source, target) = (entry.path(), to.join(entry.file_name()));
            if entry.file_type().unwrap().is_dir() {
                copy_without_locator(&source, &target, locator);
            } else if source != locator {
                fs::copy(&source, &target).unwrap();
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let catalog = Library::open(temp.path().join("catalog")).unwrap();
    let home = catalog.create_profile("work").unwrap().path;
    let profile = Library::open(&home).unwrap();
    let original = open(&profile, "work", true).unwrap().unwrap();
    let original_rels = original.instances.keys().copied().collect::<Vec<_>>();
    let original_phy = original.phy;
    drop((original, profile));
    let saved = temp.path().join("saved");
    copy_without_locator(&home, &saved, &location_path(&home));
    catalog.delete_profile_with_cleanup("work", |home| purge_profile_data(home, "work")).unwrap();
    fs::rename(&saved, &home).unwrap();
    let profile = Library::open(&home).unwrap();
    let restored = open(&profile, "work", true).unwrap().unwrap();
    assert!(!original_rels.is_empty() && !restored.instances.is_empty());
    assert!(original_rels.iter().all(|owner| !restored.instances.contains_key(owner)));
    assert_ne!(original_phy, restored.phy);
}
