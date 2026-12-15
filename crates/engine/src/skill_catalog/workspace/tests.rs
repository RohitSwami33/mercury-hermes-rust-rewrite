use super::*;
use tempfile::tempdir;

#[test]
fn saved_routines_recognize_both_catalog_ids_and_the_original_briefing() {
    assert_eq!(workspace_ids(), [WORKSPACE_ID, PREVIOUS.as_str()]);
    for id in workspace_ids() {
        assert_eq!(canonical(id), WORKSPACE_ID);
        assert_eq!(
            legacy_routine_skills(&format!("use catalog:{id} today")),
            [WORKSPACE_ID]
        );
    }
    assert_eq!(
        legacy_routine_skills(
            "follow the google-workspace skill's references/daily-brief.md procedure"
        ),
        [WORKSPACE_ID]
    );
    assert!(legacy_routine_skills("Read about Google Workspace").is_empty());
    assert_eq!(canonical("official/other"), "official/other");
}

#[test]
fn a_short_row_cannot_hide_the_valid_snapshot_or_duplicate_a_new_entry() {
    let previous = vec![
        json!(PREVIOUS.as_str()),
        json!("name"),
        json!(""),
        json!(""),
        json!("built-in"),
    ];
    let current = vec![
        json!(WORKSPACE_ID),
        json!("new name"),
        json!(""),
        json!(""),
        json!("optional"),
    ];
    let migrated = super::entries(vec![vec![json!(WORKSPACE_ID)], previous.clone()]);
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0][0], WORKSPACE_ID);
    assert_eq!(migrated[0][4], "optional");
    let refreshed = super::entries(vec![previous, current.clone()]);
    assert_eq!(refreshed, vec![current]);
}

fn view(root: &Path, id: &str) -> Result<Value> {
    merge(
        root,
        "skill_view",
        &json!({"name":format!("catalog:{id}")}),
        Err(anyhow::anyhow!("no local skill")),
    )
}

#[tokio::test]
async fn one_official_optional_entry_and_offline_install_work_on_a_clean_profile() {
    let home = tempdir().unwrap();
    let root = home.path();
    let rows: Vec<_> = super::super::entries()
        .iter()
        .filter(|e| is_official(&e.source) && e.name == "google-workspace")
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, WORKSPACE_ID);
    assert_eq!(rows[0].source, "optional");
    assert!(
        rows[0]
            .docs
            .ends_with("/skills/optional/productivity/productivity-google-workspace")
    );
    assert!(
        raw_url(PREVIOUS.as_str())
            .unwrap()
            .ends_with("/optional-skills/productivity/google-workspace/SKILL.md")
    );
    assert!(!DOCUMENTS.contains_key(PREVIOUS.as_str()));
    assert!(can_install(WORKSPACE_ID) && DOCUMENTS.contains_key(WORKSPACE_ID));
    assert!(!is_builtin(WORKSPACE_ID) && !is_builtin(PREVIOUS.as_str()));
    for id in [WORKSPACE_ID, PREVIOUS.as_str()] {
        assert!(!status(root).unwrap().installed.contains(id));
        assert!(view(root, id).is_err());
    }
    assert!(!root.join("desktop-skills.json").exists());
    let installed = install(root, WORKSPACE_ID).await.unwrap();
    assert!(installed.installed.contains(WORKSPACE_ID));
    assert!(!installed.disabled.contains(WORKSPACE_ID));
    assert!(
        view(root, WORKSPACE_ID).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("google-workspace")
    );
    assert_eq!(view(root, PREVIOUS.as_str()).unwrap()["id"], WORKSPACE_ID);
    remove(root, PREVIOUS.as_str()).unwrap();
    assert!(view(root, WORKSPACE_ID).is_err());
}

#[tokio::test]
async fn an_existing_disable_survives_the_move_and_an_install_until_explicitly_enabled() {
    let home = tempdir().unwrap();
    let root = home.path();
    let mut store = Store::default();
    store.disabled.insert(PREVIOUS.to_string());
    write(root, &store).unwrap();
    let state = status(root).unwrap();
    assert!(!state.installed.contains(WORKSPACE_ID));
    assert!(state.disabled.contains(WORKSPACE_ID));
    let next = install(root, PREVIOUS.as_str()).await.unwrap();
    assert!(next.installed.contains(WORKSPACE_ID) && next.disabled.contains(WORKSPACE_ID));
    assert!(view(root, WORKSPACE_ID).is_err());
    enable(root, WORKSPACE_ID, true).unwrap();
    assert!(view(root, WORKSPACE_ID).is_ok());
}

#[tokio::test]
async fn aliases_keep_the_original_review_identity_and_edited_copy() {
    let home = tempdir().unwrap();
    let root = home.path();
    let mut store = Store::default();
    let original = "Local reviewed guidance.";
    store
        .installed
        .insert(PREVIOUS.to_string(), original.to_owned());
    write(root, &store).unwrap();
    let previous = fs::read(root.join("desktop-skills.json")).unwrap();
    let listing = merge(
        root,
        "skills_list",
        &json!({"category":"PRODUCTIVITY"}),
        Ok(json!({"skills":[]})),
    )
    .unwrap();
    assert!(
        listing["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["category"] == "productivity")
    );
    assert_eq!(
        listing["skills"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["name"] == "google-workspace")
            .count(),
        1
    );
    assert_eq!(
        fs::read(root.join("desktop-skills.json")).unwrap(),
        previous
    );
    for id in [WORKSPACE_ID, PREVIOUS.as_str()] {
        install(root, id).await.unwrap();
        assert_eq!(
            crate::skill_catalog::document(root, id).unwrap().as_deref(),
            Some(original)
        );
        let page = view(root, id).unwrap();
        assert_eq!(page["content"], original);
        assert_eq!(page["_skill_id"], format!("catalog:{}", PREVIOUS.as_str()));
        assert_eq!(page["_skill_revision"], fingerprint(original.as_bytes()));
    }
    let uses = installed_skills(root).unwrap();
    let usage = uses.iter().find(|s| s.name == "google-workspace").unwrap();
    assert_eq!(usage.id, format!("catalog:{}", PREVIOUS.as_str()));
    assert_eq!(usage.revision, fingerprint(original.as_bytes()));
    enable(root, PREVIOUS.as_str(), false).unwrap();
    assert!(view(root, WORKSPACE_ID).is_err());
    enable(root, WORKSPACE_ID, true).unwrap();
    assert_eq!(read(root).unwrap().installed, store.installed);
}

#[tokio::test]
async fn restoring_a_built_in_skill_leaves_workspace_disabled_and_does_not_copy_the_document() {
    let home = tempdir().unwrap();
    let root = home.path();
    let id = format!("{BUILTIN_PREFIX}productivity/meeting-action-items");
    let mut store = Store::default();
    store.disabled.insert(PREVIOUS.to_string());
    write(root, &store).unwrap();
    enable(root, &id, false).unwrap();
    let state = install(root, &id).await.unwrap();
    assert!(state.installed.contains(&id));
    assert!(!state.disabled.contains(&id));
    assert!(state.disabled.contains(WORKSPACE_ID));
    assert!(read(root).unwrap().installed.is_empty());
}

#[tokio::test]
async fn conflicting_local_copies_require_review_and_related_guidance_mentions_setup() {
    let home = tempdir().unwrap();
    let root = home.path();
    let mut store = Store::default();
    store
        .installed
        .insert(PREVIOUS.to_string(), "previous".into());
    store.installed.insert(WORKSPACE_ID.into(), "new".into());
    write(root, &store).unwrap();
    assert!(status(root).unwrap().disabled.contains(WORKSPACE_ID));
    assert!(view(root, WORKSPACE_ID).is_err());
    assert!(enable(root, WORKSPACE_ID, true).is_err());
    assert!(install(root, WORKSPACE_ID).await.is_err());
    assert!(remove(root, PREVIOUS.as_str()).is_err());
    assert_eq!(read(root).unwrap().installed, store.installed);
    for name in ["weekly-review-planning", "meeting-action-items"] {
        let id = format!("{BUILTIN_PREFIX}productivity/{name}");
        assert!(
            crate::skill_catalog::document(root, &id)
                .unwrap()
                .unwrap()
                .contains("Google Workspace is optional")
        );
    }
}
