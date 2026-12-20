use super::*;
use std::path::Path;

fn skill_md(body: &str) -> String {
    format!("---\nname: deploy\ndescription: Check a deploy\n---\n{body}\n")
}

fn put(path: &str, content: &str) -> FileEdit {
    FileEdit::Put {
        path: path.into(),
        content: content.into(),
    }
}

fn approve(store: &Store, operation: Operation) -> u64 {
    let review = store.propose(vec![operation]).unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    store.read_snapshot("deploy").unwrap().skill.revision
}

fn edit(revision: u64, files: Vec<FileEdit>) -> Operation {
    Operation {
        name: "deploy".into(),
        action: SkillAction::Edit,
        expected_revision: Some(revision),
        files,
    }
}

#[test]
fn a_rollback_is_reviewed_and_restores_the_earlier_files_after_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve(
        &store,
        Operation {
            name: "deploy".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![put("SKILL.md", &skill_md("Build, then ship."))],
        },
    );
    let second = approve(
        &store,
        edit(
            first,
            vec![
                put("SKILL.md", &skill_md("Build, test, then ship.")),
                put("references/tests.md", "Run every suite."),
            ],
        ),
    );
    // A protected skill takes no rollback. Protecting and unprotecting change the revision but
    // not the files.
    let protected = store
        .set_protected("deploy", second, true)
        .unwrap()
        .revision;
    assert!(
        store
            .propose_rollback("deploy", first)
            .unwrap_err()
            .to_string()
            .contains("protected")
    );
    let protected = store
        .set_protected("deploy", protected, false)
        .unwrap()
        .revision;

    let store = Store::new(directory.path());
    let review = store.propose_rollback("deploy", first).unwrap();
    assert_eq!(
        store.read_snapshot("deploy").unwrap().skill.revision,
        protected,
        "nothing changes before the review is approved"
    );
    store.resolve(&review.id, &review.revision, true).unwrap();

    let rolled_back = Store::new(directory.path())
        .read_snapshot("deploy")
        .unwrap();
    assert_eq!(
        rolled_back.files,
        BTreeMap::from([("SKILL.md".into(), skill_md("Build, then ship."))])
    );
    assert!(rolled_back.skill.revision > protected);

    // The unprotect revision holds the second revision's files, so it can be returned to as well.
    let forward = store.propose_rollback("deploy", protected).unwrap();
    store.resolve(&forward.id, &forward.revision, true).unwrap();
    assert_eq!(
        store.read_snapshot("deploy").unwrap().files["references/tests.md"],
        "Run every suite."
    );
}

#[test]
fn a_rollback_needs_an_earlier_kept_revision_and_a_current_skill() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve(
        &store,
        Operation {
            name: "deploy".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![put("SKILL.md", &skill_md("Build, then ship."))],
        },
    );
    let error = |result: Result<ReviewSummary>| result.unwrap_err().to_string();
    assert!(error(store.propose_rollback("deploy", first)).contains("before its current revision"));
    assert!(error(store.propose_rollback("missing", 1)).contains("not found"));

    let second = approve(
        &store,
        edit(
            first,
            vec![put("SKILL.md", &skill_md("Build, test, then ship."))],
        ),
    );
    let stale = store.propose_rollback("deploy", first).unwrap();
    approve(
        &store,
        edit(second, vec![put("SKILL.md", &skill_md("Ship carefully."))]),
    );
    assert!(
        store.resolve(&stale.id, &stale.revision, true).is_err(),
        "a rollback proposed before another change cannot overwrite it"
    );
    assert!(error(store.propose_rollback("deploy", 0)).contains("No copy of deploy at revision 0"));
}

/// Change a kept copy the way damaged storage would: its row stays, what it holds does not.
fn damage(directory: &Path, sql: &str) {
    crate::db::open(directory).unwrap().execute_batch(sql).unwrap();
}

/// The files of the skill `name`, whose frontmatter names it.
fn named_skill(name: &str, content: &str) -> String {
    skill_md(content).replace("name: deploy", &format!("name: {name}"))
}

fn create(name: &str, content: &str) -> Operation {
    Operation {
        name: name.into(),
        action: SkillAction::Create,
        expected_revision: None,
        files: vec![put("SKILL.md", &named_skill(name, content))],
    }
}

fn change(name: &str, revision: u64, content: &str) -> Operation {
    Operation {
        name: name.into(),
        action: SkillAction::Edit,
        expected_revision: Some(revision),
        files: vec![put("SKILL.md", &named_skill(name, content))],
    }
}

fn approve_named(store: &Store, operation: Operation) -> u64 {
    let name = operation.name.clone();
    let review = store.propose(vec![operation]).unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    store.read_snapshot(&name).unwrap().skill.revision
}

#[test]
fn rolling_back_a_managed_guide_leaves_its_plugin_namesake_and_other_profiles_alone() {
    use crate::{plugins, skill_catalog};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let store = Store::new(root);
    let first = approve_named(&store, create("deploy", "Original"));
    approve_named(&store, change("deploy", first, "Updated"));
    let sibling_root = tempfile::tempdir().unwrap();
    let other = Store::new(sibling_root.path());
    let revision = approve_named(&other, create("deploy", "Other profile"));
    let unrelated = approve_named(&store, create("build", "Keep this guide"));
    let review = store.propose_rollback("deploy", first).unwrap();

    let id = "plugin/kit/deploy";
    let checkout = root.join("plugins/kit");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("plugin.json"), r#"{"name":"kit"}"#).unwrap();
    let publish = |text: &str, enabled| {
        let owner = plugins::stamp_fixture(root, plugins::Installed {
            name: "kit".into(), enabled, skills: vec!["deploy".into()], ..Default::default()
        });
        skill_catalog::publish_plugin_documents(
            root, "plugin/kit/", vec![(id.into(), skill_md(text))], false, || {
                std::fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&[owner])?)?;
                Ok(())
            },
        ).unwrap();
    };
    publish("Plugin v1", true);
    assert!(!skill_catalog::status(root).unwrap().disabled.contains(id));
    publish("Plugin v2", false);
    Store::new(root).resolve(&review.id, &review.revision, true).unwrap();
    assert_eq!(store.read_snapshot("deploy").unwrap().files["SKILL.md"], skill_md("Original"));
    assert_eq!(skill_catalog::document(root, id).unwrap(), Some(skill_md("Plugin v2")));
    assert!(skill_catalog::status(root).unwrap().disabled.contains(id));
    assert_eq!(store.read_snapshot("build").unwrap().skill.revision, unrelated);
    let sibling = other.read_snapshot("deploy").unwrap();
    assert_eq!(sibling.skill.revision, revision);
    assert_eq!(sibling.files["SKILL.md"], skill_md("Other profile"));
}

#[test]
fn a_revision_digest_keeps_the_skill_the_revision_and_the_bytes_apart() {
    let build = "Build, then ship.";
    assert_eq!(
        revision_digest("deploy", "21", build),
        revision_digest("deploy", "21", build),
        "the same copy of the same revision names the same digest"
    );
    // Without the field lengths, a name that ends in digits and the next skill's revision read
    // as one name.
    assert_ne!(
        revision_digest("deploy", "21", build),
        revision_digest("deploy2", "1", build),
        "a longer name and a shorter revision are not the same fields"
    );
    assert_ne!(
        revision_digest("deploy", "2", build),
        revision_digest("deploy", "2", "Build, then stop."),
        "the bytes of the copy are part of its digest"
    );
}

#[test]
fn a_rollback_refuses_a_kept_copy_whose_bytes_changed_or_were_cut() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve_named(&store, create("deploy", "Build, then ship."));
    let current = approve_named(&store, change("deploy", first, "Build, test, then ship."));

    // A copy that still decodes can hold other text than the one that was approved.
    damage(
        directory.path(),
        "UPDATE skill_revision_files SET files = replace(files, 'then ship', 'then stop')
         WHERE name = 'deploy' AND revision = '1'",
    );
    assert!(
        store
            .propose_rollback("deploy", first)
            .unwrap_err()
            .to_string()
            .contains("no longer holds the files recorded there")
    );

    // A copy cut short cannot decode at all.
    damage(
        directory.path(),
        "UPDATE skill_revision_files SET files = substr(files, 1, 12)
         WHERE name = 'deploy' AND revision = '1'",
    );
    assert!(
        Store::new(directory.path())
            .propose_rollback("deploy", first)
            .is_err(),
        "a damaged copy is refused after a restart too"
    );
    assert!(store.reviews().unwrap().is_empty(), "a refused rollback publishes no review");
    let active = store.read_snapshot("deploy").unwrap();
    assert_eq!(active.skill.revision, current, "a refused rollback changes nothing");
    assert_eq!(active.files["SKILL.md"], skill_md("Build, test, then ship."));
}

#[test]
fn a_rollback_refuses_a_kept_copy_taken_from_another_revision_or_skill() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve_named(&store, create("deploy", "Build, then ship."));
    let second = approve_named(&store, change("deploy", first, "Build, test, then ship."));
    approve_named(&store, change("deploy", second, "Ship carefully."));
    let release = approve_named(&store, create("ship", "Release, then watch."));
    approve_named(&store, change("ship", release, "Release, watch, then report."));

    // Another revision's whole copy, its digest included, is not this revision's copy.
    damage(
        directory.path(),
        "UPDATE skill_revision_files SET files = (SELECT files FROM skill_revision_files
             WHERE name = 'deploy' AND revision = '3')
         WHERE name = 'deploy' AND revision = '1';
         UPDATE skill_revision_integrity SET digest = (SELECT digest FROM skill_revision_integrity
             WHERE name = 'deploy' AND revision = '3')
         WHERE name = 'deploy' AND revision = '1'",
    );
    assert!(
        store
            .propose_rollback("deploy", first)
            .unwrap_err()
            .to_string()
            .contains("no longer holds the files recorded there")
    );

    // The whole copy recorded for another skill at the same revision is not this skill's copy.
    damage(
        directory.path(),
        "UPDATE skill_revision_files SET files = (SELECT files FROM skill_revision_files
             WHERE name = 'ship' AND revision = '2')
         WHERE name = 'deploy' AND revision = '2';
         UPDATE skill_revision_integrity SET digest = (SELECT digest FROM skill_revision_integrity
             WHERE name = 'ship' AND revision = '2')
         WHERE name = 'deploy' AND revision = '2'",
    );
    assert!(
        store
            .propose_rollback("deploy", second)
            .unwrap_err()
            .to_string()
            .contains("no longer holds the files recorded there")
    );
    assert!(store.reviews().unwrap().is_empty(), "a refused rollback publishes no review");
}

#[test]
fn a_copy_recorded_without_an_integrity_check_is_refused_rather_than_certified() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve_named(&store, create("deploy", "Build, then ship."));
    let second = approve_named(&store, change("deploy", first, "Build, test, then ship."));
    // A copy kept by a version that recorded no digest.
    damage(
        directory.path(),
        "DELETE FROM skill_revision_integrity WHERE name = 'deploy' AND revision = '2'",
    );
    let third = approve_named(&store, change("deploy", second, "Build, test, then ship carefully."));
    // Approving a change meets that copy again, and must neither certify it nor write over it.
    let fourth = approve_named(&store, change("deploy", third, "Build, test, ship."));
    let store = Store::new(directory.path());

    assert!(
        store
            .propose_rollback("deploy", second)
            .unwrap_err()
            .to_string()
            .contains("without an integrity check")
    );
    assert!(store.reviews().unwrap().is_empty(), "a refused rollback publishes no review");
    assert_eq!(
        store.read_snapshot("deploy").unwrap().skill.revision,
        fourth,
        "a refused rollback changes nothing"
    );

    // The copies this version recorded are still verified, and still roll back.
    let back = store.propose_rollback("deploy", third).unwrap();
    store.resolve(&back.id, &back.revision, true).unwrap();
    assert_eq!(
        store.read_snapshot("deploy").unwrap().files["SKILL.md"],
        skill_md("Build, test, then ship carefully.")
    );
}

#[test]
fn a_rollback_refuses_a_recorded_revision_whose_files_row_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve_named(&store, create("deploy", "Build, then ship."));
    let second = approve_named(&store, change("deploy", first, "Build, test, then ship."));
    let third = approve_named(&store, change("deploy", second, "Ship carefully."));
    // The digest proves a copy was recorded at revision 2; the files row is what was lost. Falling
    // back to revision 1 would propose files nobody asked to return to.
    damage(
        directory.path(),
        "DELETE FROM skill_revision_files WHERE name = 'deploy' AND revision = '2'",
    );
    let store = Store::new(directory.path());

    let error = store.propose_rollback("deploy", second).unwrap_err().to_string();
    assert!(error.contains("without its files"), "{error}");
    assert!(store.reviews().unwrap().is_empty(), "a refused rollback publishes no review");
    let active = store.read_snapshot("deploy").unwrap();
    assert_eq!(active.skill.revision, third, "a refused rollback changes nothing");
    assert_eq!(active.files["SKILL.md"], skill_md("Ship carefully."));
}

#[test]
fn a_state_only_revision_still_returns_the_verified_copy_before_it() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve_named(&store, create("deploy", "Build, then ship."));
    let second = approve_named(&store, change("deploy", first, "Build, test, then ship."));
    // Protecting and unprotecting change the revision and keep no copy: neither table records 3 or 4.
    let protected = store.set_protected("deploy", second, true).unwrap().revision;
    let unprotected = store.set_protected("deploy", protected, false).unwrap().revision;
    assert_eq!((protected, unprotected), (3, 4));
    approve_named(&store, change("deploy", unprotected, "Ship carefully."));

    // Revision 3 is recorded in neither table, so the copy before it answers.
    let back = Store::new(directory.path())
        .propose_rollback("deploy", protected)
        .unwrap();
    let store = Store::new(directory.path());
    store.resolve(&back.id, &back.revision, true).unwrap();
    assert_eq!(
        store.read_snapshot("deploy").unwrap().files["SKILL.md"],
        skill_md("Build, test, then ship."),
        "a revision recorded in neither table returns the copy before it"
    );
}
