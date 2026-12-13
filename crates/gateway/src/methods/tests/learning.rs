use super::*;
use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};

async fn learning_gateway() -> (tempfile::TempDir, RunningGateway) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config))
        .await
        .unwrap();
    let root = gateway.shared.library.root().to_owned();
    let memories = root.join("memories");
    fs::create_dir_all(&memories).unwrap();
    fs::write(
        memories.join("MEMORY.md"),
        "alpha note\nline two\n§\nbeta note",
    )
    .unwrap();
    fs::write(memories.join("USER.md"), "user profile note").unwrap();
    let store = Store::new(&root);
    let review = store
        .propose(vec![Operation {
            name: "learn-fixture".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![FileEdit::Put {
                path: "SKILL.md".into(),
                content: "---\nname: learn-fixture\ndescription: Learning fixture\n---\nProcedure body.\n".into(),
            }],
        }])
        .unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    (dir, gateway)
}

#[tokio::test]
async fn learning_detail_edit_delete_memory_nodes() {
    let (_dir, gateway) = learning_gateway().await;
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };

    // Detail by fingerprinted frames id.
    let frames = call("learning.frames", json!({})).await.unwrap();
    assert_eq!(frames["count"], 4);
    let bucket_nodes: Vec<Value> = frames["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|bucket| bucket["nodes"].as_array().unwrap().iter().cloned())
        .collect();
    let frame_id = |label: &str| {
        bucket_nodes
            .iter()
            .find(|node| node["label"] == label)
            .unwrap_or_else(|| panic!("{label} node in frames"))["id"]
            .clone()
    };
    let alpha_id = frame_id("alpha note");
    let beta_id = frame_id("beta note");
    let profile_id = frame_id("user profile note");
    let profile = call("learning.detail", json!({"id": profile_id}))
        .await
        .unwrap();
    assert_eq!(profile["kind"], "memory");
    assert_eq!(profile["content"], "user profile note");
    assert!(beta_id.as_str().unwrap().starts_with("memory:memory:1:"));
    let by_fingerprint = call("learning.detail", json!({"id": beta_id}))
        .await
        .unwrap();
    assert_eq!(by_fingerprint["content"], "beta note");

    // Position-only ids are refused everywhere; frames ids carry the
    // fingerprint segment that mutations and reads must present.
    let position_only = call("learning.detail", json!({"id": "memory:profile:2"}))
        .await
        .unwrap_err();
    assert!(
        position_only.message.contains("fingerprint"),
        "{position_only:?}"
    );

    // Unknown and stale ids are refused, never guessed at.
    for id in ["memory:memory:0:deadbeefdead", "no-such-skill"] {
        let refused = call("learning.detail", json!({"id": id})).await.unwrap_err();
        assert_eq!(refused.code, 4004, "{id}: {refused:?}");
    }
    assert!(call("learning.detail", json!({"id": "memory:bogus:0"})).await.is_err());
    assert!(call("learning.detail", json!({})).await.is_err());

    // Skill detail returns the managed SKILL.md.
    let skill = call("learning.detail", json!({"id": "learn-fixture"}))
        .await
        .unwrap();
    assert_eq!(skill["kind"], "skill");
    assert!(skill["content"].as_str().unwrap().contains("Procedure body."));

    // Edit rewrites only the addressed entry; the sibling is untouched.
    let edited = call(
        "learning.edit",
        json!({"id": alpha_id, "content": "alpha rewritten"}),
    )
    .await
    .unwrap();
    assert_eq!(edited["ok"], true);
    // The edit changes the entry fingerprint, so re-read its frames id.
    let frames = call("learning.frames", json!({})).await.unwrap();
    let rewritten_id = frames["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|bucket| bucket["nodes"].as_array().unwrap().iter())
        .find(|node| node["label"] == "alpha rewritten")
        .expect("rewritten node in frames")["id"]
        .clone();
    let after = call("learning.detail", json!({"id": rewritten_id}))
        .await
        .unwrap();
    assert_eq!(after["content"], "alpha rewritten");
    let sibling = call("learning.detail", json!({"id": beta_id}))
        .await
        .unwrap();
    assert_eq!(sibling["content"], "beta note");

    // Validation refusals leave the entry unchanged.
    for params in [
        json!({"id": rewritten_id, "content": "  "}),
        json!({"id": rewritten_id, "content": "x".repeat(5000)}),
        json!({"id": rewritten_id, "content": "ok", "target": "user"}),
        json!({"id": rewritten_id}),
    ] {
        assert!(call("learning.edit", params.clone()).await.is_err(), "{params}");
    }
    let unchanged = call("learning.detail", json!({"id": rewritten_id}))
        .await
        .unwrap();
    assert_eq!(unchanged["content"], "alpha rewritten");

    // Skill edit rewrites SKILL.md through the managed library.
    let skill_edit = call(
        "learning.edit",
        json!({"id": "learn-fixture", "content": "---\nname: learn-fixture\ndescription: Learning fixture\n---\nNew body.\n"}),
    )
    .await
    .unwrap();
    assert_eq!(skill_edit["ok"], true);
    let skill_after = call("learning.detail", json!({"id": "learn-fixture"}))
        .await
        .unwrap();
    assert!(skill_after["content"].as_str().unwrap().contains("New body."));

    // Delete removes the entry; a later detail refuses. Delete is not
    // capped by the write limit, like the memory tool's own remove.
    let deleted = call("learning.delete", json!({"id": beta_id}))
        .await
        .unwrap();
    assert_eq!(deleted["ok"], true);
    assert!(call("learning.detail", json!({"id": beta_id})).await.is_err());
    assert!(call("learning.delete", json!({"id": beta_id})).await.is_err());

    // Deleting a skill archives it; detail then refuses.
    let pinned = gateway.shared.library.root().to_owned();
    let store = Store::new(&pinned);
    let revision = store.read("learn-fixture", Some("SKILL.md"), false).unwrap().skill.revision;
    store.set_pinned("learn-fixture", revision, true).unwrap();
    let refused = call("learning.delete", json!({"id": "learn-fixture"}))
        .await
        .unwrap_err();
    assert!(refused.message.contains("pinned"), "{refused:?}");
    let revision = store.read("learn-fixture", Some("SKILL.md"), false).unwrap().skill.revision;
    store.set_pinned("learn-fixture", revision, false).unwrap();
    let archived = call("learning.delete", json!({"id": "learn-fixture"}))
        .await
        .unwrap();
    assert_eq!(archived["ok"], true);
    assert!(call("learning.detail", json!({"id": "learn-fixture"})).await.is_err());

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn learning_frames_are_bounded_and_shaped() {
    let (_dir, gateway) = learning_gateway().await;
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };

    let frames = call(
        "learning.frames",
        json!({"cols": 100000, "rows": 100000, "frames": 100000}),
    )
    .await
    .unwrap();
    assert_eq!(frames["count"], 4);
    assert_eq!(frames["truncated"], false);
    assert_eq!(frames["errors"], json!([]));
    assert_eq!(frames["cols"], 240);
    assert_eq!(frames["rows"], 60);
    assert_eq!(frames["frames"].as_array().unwrap().len(), 240);
    assert_eq!(frames["legend"][0]["label"], "skills (1)");
    assert_eq!(frames["legend"][1]["label"], "memories (3)");
    assert_eq!(frames["summary"][0], "1 learned skills · 3 memories");
    let first = &frames["frames"][0];
    assert_eq!(first["reveal"], 0.0);
    assert!(first["grid"].as_array().is_some_and(|grid| !grid.is_empty()));
    let last = &frames["frames"][239];
    assert_eq!(last["visible"], 4);

    // Below-minimum requests clamp the way the stock renderer does.
    let small = call(
        "learning.frames",
        json!({"cols": 1, "rows": 1, "frames": 1}),
    )
    .await
    .unwrap();
    assert_eq!(small["cols"], 44);
    assert_eq!(small["rows"], 14);
    assert_eq!(small["frames"].as_array().unwrap().len(), 2);

    // Malformed sizes refuse instead of falling back silently.
    assert!(call("learning.frames", json!({"cols": "wide"})).await.is_err());
    assert!(call("learning.frames", json!({"frames": -1})).await.is_err());
    assert!(call("learning.frames", json!({"bogus": 1})).await.is_err());

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn learning_verbs_stay_private_and_member_refused() {
    let (_dir, gateway) = learning_gateway().await;
    // Classification mirrors skill.learning.graph: an unscoped profile
    // operation with no member actions, so members neither discover nor
    // call any learning verb (authorize_member_rpc denies unscoped
    // targets outright).
    for method in [
        "learning.delete",
        "learning.detail",
        "learning.edit",
        "learning.frames",
    ] {
        let operation = crate::teams::actions::classify(method, &json!({})).unwrap();
        assert_eq!(operation.target, crate::teams::actions::Target::UnscopedProfile, "{method}");
        assert!(operation.actions.is_empty(), "{method}");
        assert!(METHODS.contains(&method), "{method} advertised");
        assert!(PRIVATE.contains(&method), "{method} private");
    }
    // A canonical but non-local peer is refused by the PRIVATE gate.
    let remote = peer(false);
    for (method, params) in [
        ("learning.detail", json!({"id": "learn-fixture"})),
        ("learning.frames", json!({})),
        ("learning.edit", json!({"id": "learn-fixture", "content": "x"})),
        ("learning.delete", json!({"id": "learn-fixture"})),
    ] {
        let refused = gateway
            .shared
            .dispatch(method, &params, &remote)
            .await
            .unwrap_err();
        assert_eq!(refused.code, 4403, "{method}: {refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

async fn frame_node_id(gateway: &RunningGateway, local: &Peer, label: &str) -> Value {
    let frames = gateway
        .shared
        .dispatch("learning.frames", &json!({}), local)
        .await
        .unwrap();
    frames["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|bucket| bucket["nodes"].as_array().unwrap().iter())
        .find(|node| node["label"] == label)
        .unwrap_or_else(|| panic!("{label} node in frames"))["id"]
        .clone()
}

#[tokio::test]
async fn learning_position_only_ids_refuse_mutations_after_delete() {
    let (_dir, gateway) = learning_gateway().await;
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };

    let alpha_id = frame_node_id(&gateway, &local, "alpha note").await;
    let beta_id = frame_node_id(&gateway, &local, "beta note").await;

    // Position-only ids refuse on every verb while the store is intact.
    for id in ["memory:memory:0", "memory:memory:1"] {
        for method in ["learning.detail", "learning.delete"] {
            let refused = call(method, json!({"id": id})).await.unwrap_err();
            assert!(
                refused.message.contains("fingerprint"),
                "{method} {id}: {refused:?}"
            );
        }
        let refused = call("learning.edit", json!({"id": id, "content": "retargeted"}))
            .await
            .unwrap_err();
        assert!(
            refused.message.contains("fingerprint"),
            "learning.edit {id}: {refused:?}"
        );
    }

    // Remove entry 0 by its fingerprinted id; the stale position-only id
    // for old entry 1 would now name the survivor positionally and must
    // still refuse rather than retarget.
    assert_eq!(
        call("learning.delete", json!({"id": alpha_id})).await.unwrap()["ok"],
        true
    );
    for id in ["memory:memory:0", "memory:memory:1"] {
        assert!(call("learning.detail", json!({"id": id})).await.is_err(), "{id}");
        assert!(
            call("learning.edit", json!({"id": id, "content": "retargeted"}))
                .await
                .is_err(),
            "{id}"
        );
        assert!(call("learning.delete", json!({"id": id})).await.is_err(), "{id}");
    }
    let survivor = call("learning.detail", json!({"id": beta_id})).await.unwrap();
    assert_eq!(survivor["content"], "beta note");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn learning_memory_edit_refuses_forged_entry_content() {
    let (_dir, gateway) = learning_gateway().await;
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };
    let alpha_id = frame_node_id(&gateway, &local, "alpha note").await;

    for content in [
        "forged replacement\n\u{00a7}\ninjected entry",
        "[BLOCKED: MEMORY.md entry contained threat pattern(s): prompt_injection.] forged",
    ] {
        let refused = call("learning.edit", json!({"id": alpha_id, "content": content}))
            .await
            .unwrap_err();
        assert!(
            refused.message.contains("delimiter") || refused.message.contains("[BLOCKED:"),
            "{content:?}: {refused:?}"
        );
    }
    let unchanged = call("learning.detail", json!({"id": alpha_id})).await.unwrap();
    assert_eq!(unchanged["content"], "alpha note\nline two");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn learning_installed_skill_detail_and_managed_only_refusals() {
    let (_dir, gateway) = learning_gateway().await;
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };
    let root = gateway.shared.library.root().to_owned();

    // A built-in catalog skill resolves by its catalog id for detail.
    let builtin = mercury_engine::skill_catalog::installed_skills(&root)
        .unwrap()
        .into_iter()
        .next()
        .expect("builtin catalog skill installed")
        .id;
    let detail = call("learning.detail", json!({"id": &builtin})).await.unwrap();
    assert_eq!(detail["kind"], "skill");
    assert!(!detail["content"].as_str().unwrap().is_empty());

    // Installed skills stay read-only here: edit and delete refuse with
    // the managed-only message.
    for (method, params) in [
        ("learning.edit", json!({"id": &builtin, "content": "replacement"})),
        ("learning.delete", json!({"id": &builtin})),
    ] {
        let refused = call(method, params).await.unwrap_err();
        assert!(
            refused.message.contains("Only managed skills can be changed here"),
            "{method}: {refused:?}"
        );
    }

    // Two installed documents sharing a slug: the bare slug is ambiguous
    // and refuses; each full catalog id resolves its own document.
    mercury_engine::skill_catalog::put_documents(
        &root,
        "",
        vec![
            ("ordinary/local/dupscan".into(), "first document".into()),
            ("other/local/dupscan".into(), "second document".into()),
        ],
    )
    .unwrap();
    let ambiguous = call("learning.detail", json!({"id": "dupscan"})).await.unwrap_err();
    assert!(ambiguous.message.contains("multiple installed"), "{ambiguous:?}");
    let first = call("learning.detail", json!({"id": "catalog:ordinary/local/dupscan"}))
        .await
        .unwrap();
    assert_eq!(first["content"], "first document");
    let second = call("learning.detail", json!({"id": "other/local/dupscan"}))
        .await
        .unwrap();
    assert_eq!(second["content"], "second document");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn learning_frames_caps_nodes_and_surfaces_load_errors() {
    let (_dir, gateway) = learning_gateway().await;
    let local = peer(true);
    let root = gateway.shared.library.root().to_owned();
    let memories = root.join("memories");

    // 600 memory entries plus 1 skill exceed the 512-node cap.
    let entries: Vec<String> = (0..600).map(|index| format!("bulk entry {index}")).collect();
    fs::write(memories.join("MEMORY.md"), entries.join("\n\u{00a7}\n")).unwrap();
    let frames = gateway
        .shared
        .dispatch("learning.frames", &json!({}), &local)
        .await
        .unwrap();
    assert_eq!(frames["truncated"], true);
    assert_eq!(frames["count"], 512);
    assert_eq!(frames["errors"], json!([]));
    let returned: usize = frames["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|bucket| bucket["nodes"].as_array().unwrap().len())
        .sum();
    assert_eq!(returned, 512);

    // A partial load failure surfaces in `errors` instead of silently
    // dropping the unreadable source.
    fs::remove_file(memories.join("MEMORY.md")).unwrap();
    fs::create_dir(memories.join("MEMORY.md")).unwrap();
    let frames = gateway
        .shared
        .dispatch("learning.frames", &json!({}), &local)
        .await
        .unwrap();
    assert_eq!(frames["truncated"], false);
    let errors = frames["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|error| error.as_str().unwrap_or_default().contains("MEMORY.md")),
        "{errors:?}"
    );

    gateway.shutdown().await.unwrap();
}
