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

    // Detail by legacy position id and by fingerprinted frames id.
    let legacy = call("learning.detail", json!({"id": "memory:profile:2"}))
        .await
        .unwrap();
    assert_eq!(legacy["kind"], "memory");
    assert_eq!(legacy["content"], "user profile note");
    let frames = call("learning.frames", json!({})).await.unwrap();
    assert_eq!(frames["count"], 4);
    let bucket_nodes: Vec<Value> = frames["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|bucket| bucket["nodes"].as_array().unwrap().iter().cloned())
        .collect();
    let beta = bucket_nodes
        .iter()
        .find(|node| node["label"] == "beta note")
        .expect("beta node in frames");
    assert!(beta["id"].as_str().unwrap().starts_with("memory:memory:1:"));
    let by_fingerprint = call("learning.detail", json!({"id": beta["id"]}))
        .await
        .unwrap();
    assert_eq!(by_fingerprint["content"], "beta note");

    // Unknown and stale ids are refused, never guessed at.
    for id in ["memory:memory:9", "memory:memory:0:deadbeefdead", "no-such-skill"] {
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
        json!({"id": "memory:memory:0", "content": "alpha rewritten"}),
    )
    .await
    .unwrap();
    assert_eq!(edited["ok"], true);
    let after = call("learning.detail", json!({"id": "memory:memory:0"}))
        .await
        .unwrap();
    assert_eq!(after["content"], "alpha rewritten");
    let sibling = call("learning.detail", json!({"id": "memory:memory:1"}))
        .await
        .unwrap();
    assert_eq!(sibling["content"], "beta note");

    // Validation refusals leave the entry unchanged.
    for params in [
        json!({"id": "memory:memory:0", "content": "  "}),
        json!({"id": "memory:memory:0", "content": "x".repeat(5000)}),
        json!({"id": "memory:memory:0", "content": "ok", "target": "user"}),
        json!({"id": "memory:memory:0"}),
    ] {
        assert!(call("learning.edit", params.clone()).await.is_err(), "{params}");
    }
    let unchanged = call("learning.detail", json!({"id": "memory:memory:0"}))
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
    let deleted = call("learning.delete", json!({"id": "memory:memory:1"}))
        .await
        .unwrap();
    assert_eq!(deleted["ok"], true);
    assert!(call("learning.detail", json!({"id": "memory:memory:1"})).await.is_err());
    assert!(call("learning.delete", json!({"id": "memory:memory:1"})).await.is_err());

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
