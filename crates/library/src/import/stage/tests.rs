use super::*;
use crate::import::preview::tests::profile;

const SKILL: &str = "---\nname: deploy-check\ndescription: Check a deploy before it ships\n---\nRun the checks in references/steps.md.\n";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn import(library: &Library, root: &Path) -> ProfileImportReport {
    let preview = preview_upstream_profile(root).unwrap();
    library.import_upstream_profile(root, &preview).unwrap()
}

/// The persona and note files among `items`; settings have their own tests.
fn labels(items: &[PreviewItem]) -> Vec<&str> {
    let mut labels: Vec<&str> = items
        .iter()
        .filter(|item| matches!(item.kind, PreviewKind::Persona | PreviewKind::Memory))
        .map(|item| item.label.as_str())
        .collect();
    labels.sort_unstable();
    labels
}

#[test]
fn persona_notes_and_skills_arrive_and_skills_wait_for_review() {
    let fixture = profile();
    write(
        &fixture.root.join("skills/ops/deploy-check/SKILL.md"),
        SKILL,
    );
    write(
        &fixture
            .root
            .join("skills/ops/deploy-check/references/steps.md"),
        "1. Build\n2. Smoke test\n",
    );
    let references = fixture.root.join("skills/ops/deploy-check/references");
    write(&references.join("a/b/c/deep.md"), "Four folders down.\n");
    write(
        &references.join("a/b/c/d/deeper.md"),
        "Too deep to carry.\n",
    );
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();

    let first = import(&library, &fixture.root);
    assert_eq!(labels(&first.copied), ["SOUL.md", "memories/MEMORY.md"]);
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md")).unwrap(),
        "Be brief.\n"
    );
    assert_eq!(
        fs::read_to_string(library.root().join("memories/MEMORY.md")).unwrap(),
        "Uses tabs.\n"
    );

    let [(item, review)] = first.reviews.as_slice() else {
        panic!("one skill review: {:?}", first.reviews)
    };
    assert_eq!(item.label, "ops/deploy-check");
    assert_eq!(review.skills, ["deploy-check"]);
    let store = Store::new(library.root());
    assert!(
        store.list(true).unwrap().is_empty(),
        "a staged skill is not used before its review is accepted"
    );
    let change = store.review(&review.id).unwrap();
    assert_eq!(change.skills, ["deploy-check"]);

    // A skill Mercury cannot hold as it is stays behind, with the reason.
    let invalid = first
        .pending
        .iter()
        .find(|item| item.label == "writing/release-notes")
        .unwrap();
    assert!(
        invalid.reason.starts_with("Not staged: SKILL.md"),
        "{}",
        invalid.reason
    );

    // Importing again copies nothing twice and reuses the first review.
    let second = import(&library, &fixture.root);
    assert_eq!(labels(&second.copied), labels(&first.copied));
    assert_eq!(second.reviews[0].1.id, review.id);
    assert_eq!(store.reviews().unwrap().len(), 1);

    // Once accepted, the same skill is already there and nothing new is proposed.
    store.resolve(&review.id, &review.revision, true).unwrap();
    let files: Vec<String> = store
        .read_snapshot("deploy-check")
        .unwrap()
        .files
        .into_keys()
        .collect();
    assert_eq!(
        files,
        [
            "SKILL.md",
            "references/a/b/c/deep.md",
            "references/steps.md"
        ]
    );
    let third = import(&library, &fixture.root);
    assert!(third.reviews.is_empty(), "{:?}", third.reviews);
    assert!(
        third
            .copied
            .iter()
            .any(|item| item.label == "ops/deploy-check")
    );
}

#[test]
fn imported_ownership_survives_cross_client_edit_and_reviewed_rollback() {
    let fixture = profile();
    let path = fixture.root.join("skills/ops/deploy-check/SKILL.md");
    write(&path, SKILL);
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("destination")).unwrap();
    let reviewer = Store::new(library.root());
    let report = import(&library, &fixture.root);
    let proposed = &report.reviews[0].1;
    assert!(reviewer.list(false).unwrap().is_empty());
    let detail = reviewer.review(&proposed.id).unwrap();
    assert_eq!(detail.origin, Some(ProposalOrigin::ProfileImport));
    assert_eq!(detail.revision, proposed.revision);
    reviewer.resolve(&detail.id, &detail.revision, true).unwrap();
    let read = || Store::new(library.root()).read_snapshot("deploy-check").unwrap();
    let first = read();
    assert_eq!(first.skill.origin, "profile_import");

    let edited = SKILL.replace("Run the checks", "Run all checks");
    let edit = reviewer.propose_from(
        vec![Operation {
            name: first.skill.name.clone(),
            action: SkillAction::Edit,
            expected_revision: Some(first.skill.revision),
            files: vec![FileEdit::Put { path: "SKILL.md".into(), content: edited.clone() }],
        }],
        ProposalSource { origin: ProposalOrigin::Refined, session_id: None },
    ).unwrap();
    let other = Store::new(library.root());
    let diff = other.review(&edit.id).unwrap();
    assert_eq!(diff.origin, Some(ProposalOrigin::Refined));
    assert!(serde_json::to_string(&diff.changes).unwrap().contains("Run all checks"));
    assert!(other.resolve(&edit.id, "stale", true).is_err());
    assert_eq!(read().files, first.files);
    other.resolve(&diff.id, &diff.revision, true).unwrap();
    assert_eq!(read().files["SKILL.md"], edited);
    let conflict = import(&library, &fixture.root);
    assert!(conflict.reviews.is_empty());
    assert!(conflict.pending.iter().any(|item| item.label == "ops/deploy-check" && item.reason.contains("already has")));
    assert_eq!(read().files["SKILL.md"], edited);

    let rollback = other.propose_rollback("deploy-check", first.skill.revision).unwrap();
    reviewer.resolve(&rollback.id, &rollback.revision, true).unwrap();
    let restored = read();
    assert_eq!(restored.files, first.files);
    assert_eq!(restored.skill.origin, "profile_import");
    assert!(restored.skill.revision > first.skill.revision);
    assert_eq!(fs::read_to_string(path).unwrap(), SKILL);

    let archive = other.propose(vec![Operation {
        name: "deploy-check".into(),
        action: SkillAction::Archive,
        expected_revision: Some(restored.skill.revision),
        files: vec![],
    }]).unwrap();
    reviewer.resolve(&archive.id, &archive.revision, true).unwrap();
    let retry = import(&library, &fixture.root);
    assert!(retry.reviews.is_empty());
    assert!(retry.pending.iter().any(|item| item.label == "ops/deploy-check" && item.reason.contains("approved")));
    assert!(other.list(false).unwrap().is_empty());
}

#[test]
fn a_rejected_import_is_not_listed_as_awaiting_review_on_retry() {
    let fixture = profile();
    write(&fixture.root.join("skills/ops/deploy-check/SKILL.md"), SKILL);
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("destination")).unwrap();
    let first = import(&library, &fixture.root);
    let (_, proposal) = &first.reviews[0];
    let store = Store::new(library.root());
    store.resolve(&proposal.id, &proposal.revision, false).unwrap();
    let retry = import(&library, &fixture.root);
    assert!(retry.reviews.is_empty());
    assert!(retry.pending.iter().any(|item| item.label == "ops/deploy-check" && item.reason.contains("rejected")));
    assert!(store.list(true).unwrap().is_empty());
    assert!(store.reviews().unwrap().is_empty());
}

#[test]
fn mercury_keeps_its_own_persona_and_notes() {
    let fixture = profile();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    write(&library.root().join("SOUL.md"), "Be thorough.\n");
    write(&library.root().join("memories/MEMORY.md"), "  \n");

    let report = import(&library, &fixture.root);
    let persona = report
        .pending
        .iter()
        .find(|item| item.kind == PreviewKind::Persona)
        .unwrap();
    assert!(
        persona.reason.contains("already has its own SOUL.md"),
        "{}",
        persona.reason
    );
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md")).unwrap(),
        "Be thorough.\n"
    );
    assert_eq!(
        labels(&report.copied),
        ["memories/MEMORY.md"],
        "an empty note is filled in"
    );
    assert_eq!(
        fs::read_to_string(library.root().join("memories/MEMORY.md")).unwrap(),
        "Uses tabs.\n"
    );
}

#[test]
fn preview_explains_why_disabled_skills_stay_behind() {
    let fixture = profile();
    for (folder, name) in [
        ("ops/deploy-check", "deploy-check"),
        ("ops/old-deploy", "legacy-deploy"),
        ("notes/by-path", "by-path"),
        ("meta/hermes-agent", "hermes-agent"),
    ] {
        write(
            &fixture.root.join(format!("skills/{folder}/SKILL.md")),
            &SKILL.replace("deploy-check", name),
        );
    }
    // Disable by name and path, including the built-in skill that always stays enabled.
    write(
        &fixture.root.join("config.yaml"),
        "skills:\n  disabled: [legacy-deploy, notes/by-path, hermes-agent, old-deploy]\n",
    );
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let skill = |label: &str| {
        preview
            .items
            .iter()
            .find(|item| item.kind == PreviewKind::Skill && item.label == label)
            .unwrap()
    };
    for label in ["ops/old-deploy", "notes/by-path"] {
        let item = skill(label);
        assert_eq!(item.disposition, Disposition::Skip, "{label}");
        assert_eq!(item.destination, None, "{label}");
        assert!(
            item.reason.contains("turned off in the source profile"),
            "{}",
            item.reason
        );
    }
    for label in ["ops/deploy-check", "meta/hermes-agent"] {
        assert_eq!(skill(label).disposition, Disposition::Preserve, "{label}");
    }

    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();
    let mut staged: Vec<&str> = report
        .reviews
        .iter()
        .map(|(item, _)| item.label.as_str())
        .collect();
    staged.sort_unstable();
    assert_eq!(staged, ["meta/hermes-agent", "ops/deploy-check"]);
    assert!(
        report
            .pending
            .iter()
            .chain(&report.copied)
            .all(|item| !item.label.ends_with("old-deploy") && !item.label.ends_with("by-path"))
    );
}

#[test]
fn disabled_skills_accept_one_name_or_a_stringified_list() {
    for disabled in ["legacy-deploy", "'[\"legacy-deploy\"]'"] {
        let fixture = profile();
        write(
            &fixture.root.join("skills/ops/old-deploy/SKILL.md"),
            &SKILL.replace("deploy-check", "legacy-deploy"),
        );
        write(
            &fixture.root.join("config.yaml"),
            &format!("skills:\n  disabled: {disabled}\n"),
        );
        let preview = preview_upstream_profile(&fixture.root).unwrap();
        let item = preview
            .items
            .iter()
            .find(|item| item.label == "ops/old-deploy")
            .unwrap();
        assert_eq!(item.disposition, Disposition::Skip, "{disabled}");
    }
}

#[test]
fn a_skill_over_sixty_four_files_stays_behind() {
    let fixture = profile();
    write(
        &fixture.root.join("skills/ops/big/SKILL.md"),
        &SKILL.replace("deploy-check", "big"),
    );
    for n in 0..64 {
        write(
            &fixture
                .root
                .join(format!("skills/ops/big/references/{n}.md")),
            "step\n",
        );
    }
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = import(&library, &fixture.root);
    let big = report
        .pending
        .iter()
        .find(|item| item.label == "ops/big")
        .unwrap();
    assert!(big.reason.contains("more than 64 files"), "{}", big.reason);
    assert!(report.reviews.is_empty());
}

#[cfg(unix)]
#[test]
fn an_unreadable_mercury_file_stops_the_import_and_stays_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = profile();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let soul = library.root().join("SOUL.md");
    write(&soul, "Mine.\n");
    fs::set_permissions(&soul, fs::Permissions::from_mode(0o000)).unwrap();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let result = library.import_upstream_profile(&fixture.root, &preview);
    fs::set_permissions(&soul, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(format!("{:#}", result.unwrap_err()).contains("SOUL.md"));
    assert_eq!(fs::read_to_string(&soul).unwrap(), "Mine.\n");
}
