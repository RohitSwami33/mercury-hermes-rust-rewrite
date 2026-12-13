use super::*;

async fn start_gateway(dir: &tempfile::TempDir) -> (RunningGateway, PathBuf) {
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_owned();
    (gateway, root)
}

/// A bundled builtin catalog entry (id, name, category, description),
/// found dynamically so no catalog identifier is spelled in the test.
fn builtin_fixture(root: &Path) -> (String, String, String, String) {
    let entry = skill_catalog::entries()
        .iter()
        .find(|entry| {
            entry.source == "built-in"
                && skill_catalog::document(root, &entry.id).unwrap().is_some()
        })
        .expect("the catalog bundles a builtin skill");
    (
        entry.id.clone(),
        entry.name.clone(),
        entry.category.clone(),
        entry.description.clone(),
    )
}

#[tokio::test]
async fn skills_manage_lists_searches_browses_and_inspects() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let (builtin_id, builtin_name, builtin_category, builtin_description) =
        builtin_fixture(&root);
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("skills.manage", &params, &local).await;

    // A stored custom document lists under its path category; a managed
    // skill lists under the general heading.
    skill_catalog::put_documents(
        &root,
        "custom/",
        vec![(
            "custom/demo".into(),
            "---\nname: demo\ndescription: Fixture\n---\nBody".into(),
        )],
    )
    .unwrap();
    {
        use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};
        let store = Store::new(&root);
        let proposal = store
            .propose(vec![Operation {
                name: "listed-fixture".into(),
                action: SkillAction::Create,
                expected_revision: None,
                files: vec![FileEdit::Put {
                    path: "SKILL.md".into(),
                    content: "---\nname: listed-fixture\ndescription: Fixture\n---\nBody\n"
                        .into(),
                }],
            }])
            .unwrap();
        store.resolve(&proposal.id, &proposal.revision, true).unwrap();
    }

    let listed = call(json!({})).await.unwrap();
    assert!(listed["skills"]["custom"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == "demo"));
    assert!(listed["skills"]["general"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == "listed-fixture"));
    assert!(listed["skills"][&builtin_category]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == &builtin_name));

    // A turned-off builtin leaves the list.
    skill_catalog::enable(&root, &builtin_id, false).unwrap();
    let listed = call(json!({"action":"list"})).await.unwrap();
    assert!(!listed["skills"][&builtin_category]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == &builtin_name));
    skill_catalog::enable(&root, &builtin_id, true).unwrap();

    // Non-owners may read every read action.
    let other = peer(false);
    for params in [
        json!({"action":"list"}),
        json!({"action":"search","query":builtin_name}),
        json!({"action":"browse","page":1,"page_size":2}),
        json!({"action":"inspect","query":builtin_id}),
    ] {
        assert!(gateway
            .shared
            .dispatch("skills.manage", &params, &other)
            .await
            .is_ok());
    }

    // Search finds the builtin by its slug and caps its hits.
    let searched = call(json!({"action":"search","query":builtin_name})).await.unwrap();
    let results = searched["results"].as_array().unwrap();
    assert!(!results.is_empty());
    assert!(results.len() <= 50);
    assert!(results.iter().any(|hit| hit["name"] == builtin_name
        && hit["description"] == builtin_description));
    assert!(results
        .iter()
        .all(|hit| hit["name"].is_string() && hit["description"].is_string()));
    let empty = call(json!({"action":"search","query":"zzqqxx-no-match"})).await.unwrap();
    assert_eq!(empty["results"], json!([]));
    let missing = call(json!({"action":"search"})).await.unwrap_err();
    assert!(missing.message.contains("query is required"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn skills_manage_browse_pages_and_inspect_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let (builtin_id, builtin_name, _category, builtin_description) = builtin_fixture(&root);
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("skills.manage", &params, &local).await;
    let total = skill_catalog::entries().len();

    let first = call(json!({"action":"browse","page":1,"page_size":2})).await.unwrap();
    assert_eq!(first["page"], 1);
    assert_eq!(first["total"].as_u64(), Some(total as u64));
    assert_eq!(
        first["total_pages"].as_u64(),
        Some((total as u64).div_ceil(2))
    );
    assert_eq!(first["items"].as_array().unwrap().len(), 2);
    assert!(first["items"][0]["identifier"].is_string());
    assert!(first["items"][0]["source"].is_string());

    // Digits in `query` are the legacy page spelling.
    let second = call(json!({"action":"browse","query":"2","page_size":2})).await.unwrap();
    assert_eq!(second["page"], 2);
    assert_ne!(second["items"][0]["identifier"], first["items"][0]["identifier"]);

    // A past-the-end page answers empty items at the same totals.
    let past_page = first["total_pages"].as_u64().unwrap() + 1;
    let past = call(
        json!({"action":"browse","page":past_page,"page_size":2}),
    )
    .await
    .unwrap();
    assert_eq!(past["items"], json!([]));
    assert_eq!(past["total"], first["total"]);

    for (params, needle) in [
        (json!({"action":"browse","page":0}), "page must be at least 1"),
        (json!({"action":"browse","page_size":0}), "page_size must be between"),
        (json!({"action":"browse","page":"1"}), "nonnegative integer"),
    ] {
        let refused = call(params).await.unwrap_err();
        assert!(refused.message.contains(needle));
    }

    // Inspect by full identifier previews the bundled document.
    let inspected = call(json!({"action":"inspect","query":builtin_id})).await.unwrap();
    assert_eq!(inspected["info"]["identifier"], builtin_id);
    assert_eq!(inspected["info"]["name"], builtin_name);
    assert_eq!(inspected["info"]["description"], builtin_description);
    let preview = inspected["info"]["skill_md_preview"].as_str().unwrap();
    assert!(preview.starts_with("---"));

    // An identifier that resolves nowhere answers the empty info object.
    let nowhere = call(json!({"action":"inspect","query":"no-such-skill-identifier-zzz"}))
        .await
        .unwrap();
    assert_eq!(nowhere, json!({"info": {}}));
    let missing = call(json!({"action":"inspect"})).await.unwrap_err();
    assert!(missing.message.contains("query is required"));

    // A slug shared by several entries refuses instead of guessing.
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for entry in skill_catalog::entries() {
        *counts.entry(entry.name.as_str()).or_default() += 1;
    }
    let shared_slug = counts
        .iter()
        .find(|(name, count)| **count > 1 && **name != builtin_name)
        .map(|(name, _)| (*name).to_owned())
        .expect("the catalog shares a slug across sources");
    let ambiguous = call(json!({"action":"inspect","query":shared_slug})).await.unwrap_err();
    assert!(ambiguous.message.contains("multiple"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn skills_manage_installs_only_for_owners_and_exact_action() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let (builtin_id, builtin_name, _category, _description) = builtin_fixture(&root);
    let local = peer(true);
    let call = async |params: Value| gateway.shared.dispatch("skills.manage", &params, &local).await;

    skill_catalog::enable(&root, &builtin_id, false).unwrap();
    assert!(skill_catalog::status(&root).unwrap().disabled.contains(&builtin_id));

    // A non-owner's exact install is refused and changes nothing.
    let other = peer(false);
    let denied = gateway
        .shared
        .dispatch("skills.manage", &json!({"action":"install","query":builtin_id}), &other)
        .await
        .unwrap_err();
    assert_eq!(denied.code, 4403);
    assert!(skill_catalog::status(&root).unwrap().disabled.contains(&builtin_id));

    // A padded action spelling the gate does not see as a write never
    // executes one either: the handler refuses it as unknown.
    let padded = gateway
        .shared
        .dispatch("skills.manage", &json!({"action":" install ","query":builtin_id}), &other)
        .await
        .unwrap_err();
    assert!(padded.message.contains("Unknown skills.manage action"));
    assert!(skill_catalog::status(&root).unwrap().disabled.contains(&builtin_id));

    // The owner installs by full identifier; the skill is live again.
    let installed = call(json!({"action":"install","query":builtin_id})).await.unwrap();
    assert_eq!(installed, json!({"installed": true, "name": builtin_name}));
    let status = skill_catalog::status(&root).unwrap();
    assert!(status.installed.contains(&builtin_id));
    assert!(!status.disabled.contains(&builtin_id));

    // Hub-only catalog entries refuse honestly and install nothing.
    let hub_only = skill_catalog::entries()
        .iter()
        .find(|entry| !skill_catalog::can_install(&entry.id))
        .expect("the catalog carries hub-only entries")
        .clone();
    let refused = call(json!({"action":"install","query":hub_only.id})).await.unwrap_err();
    assert!(refused.message.contains("publisher's hub"));
    assert!(!skill_catalog::status(&root).unwrap().installed.contains(&hub_only.id));

    let unknown = call(json!({"action":"install","query":"no-such-skill-identifier-zzz"}))
        .await
        .unwrap_err();
    assert!(unknown.message.contains("No catalog skill"));
    let missing = call(json!({"action":"install"})).await.unwrap_err();
    assert!(missing.message.contains("query is required"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn skills_manage_validates_params_and_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    for (params, needle) in [
        (json!({"action":"explode"}), "Unknown skills.manage action"),
        (json!({"action":""}), "Unknown skills.manage action"),
        (json!({"action":"list","bogus":1}), "Unknown skills.manage parameter"),
        (json!({"action":"list","profile":7}), "must be a string"),
    ] {
        let refused = call("skills.manage", params).await.unwrap_err();
        assert!(refused.message.contains(needle));
    }
    let refused = call("skills.manage", json!({"action":false})).await.unwrap_err();
    assert_eq!(refused.code, -32602);
    let refused = call("skills.manage", json!([])).await.unwrap_err();
    assert!(refused.message.contains("params must be an object"));

    // Naming this authority's own profile serves this profile; naming
    // another profile is refused by the central dispatch fence before
    // the handler runs.
    skill_catalog::put_documents(
        &root,
        "custom/",
        vec![(
            "custom/demo".into(),
            "---\nname: demo\ndescription: Fixture\n---\nBody".into(),
        )],
    )
    .unwrap();
    let own_name = gateway.shared.profile_name.clone();
    let mine = call("skills.manage", json!({"profile":own_name})).await.unwrap();
    assert!(mine["skills"]["custom"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == "demo"));
    let foreign = call("skills.manage", json!({"profile":"no-such-profile-zzz"}))
        .await
        .unwrap_err();
    assert_eq!(foreign.code, 4001);

    gateway.shutdown().await.unwrap();
}
