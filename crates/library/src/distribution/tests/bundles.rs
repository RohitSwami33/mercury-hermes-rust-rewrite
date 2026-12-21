use super::*;

#[test]
fn distribution_skill_refresh_is_a_three_way_update_without_a_timeline() {
    let tmp = tempfile::tempdir().unwrap();
    let source = directory(tmp.path(), "source");
    let root = tmp.path().join("store");
    authored(&source);
    let same = "skills/arxiv/references/also.md";
    let edited = "skills/arxiv/references/guide.md";
    let mine = "skills/arxiv/references/mine.md";
    let guide = "skills/arxiv/SKILL.md";
    write_files(&source, &[(same, "first")]);
    let library = Library::open(&root).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(&home, &[(edited, "operator"), (mine, "private")]);
    write_files(&source, &[(guide, "next guide"), (same, "second"), (edited, "author")]);
    let owner = fs::read(home.join(IDENTITY_FILE)).unwrap();
    drop(library);

    for force in [false, true] {
        let report = Library::open(&root).unwrap().update_distribution("research-agent", force).unwrap();
        assert_eq!(report.review, [edited]);
        for (name, value) in [(guide, "next guide"), (same, "second"), (edited, "operator"), (mine, "private")] {
            assert_eq!(fs::read_to_string(home.join(name)).unwrap(), value);
        }
        assert!(report.kept.iter().any(|p| p == mine));
        assert!(!report.written.iter().any(|p| p == edited || p == mine));
        assert_eq!(fs::read(home.join(IDENTITY_FILE)).unwrap(), owner);
        assert!(!serde_json::to_string(&report).unwrap().contains("operator"));
    }
    fs::copy(source.join(edited), home.join(edited)).unwrap();
    let library = Library::open(&root).unwrap();
    assert!(library.update_distribution("research-agent", false).unwrap().review.is_empty());
    fs::remove_file(source.join(edited)).unwrap();
    library.update_distribution("research-agent", false).unwrap();
    assert!(!home.join(edited).exists());
    assert!(home.join(mine).is_file());
}

#[test]
fn occupied_skill_backup_and_unreadable_subtree_leave_the_revision_intact() {
    let tmp = tempfile::tempdir().unwrap();
    let source = directory(tmp.path(), "source");
    authored(&source);
    let library = Library::open(tmp.path().join("store")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    let guide = home.join("skills/arxiv/SKILL.md");
    let before = fs::read(&guide).unwrap();
    authored_second(&source);
    fs::write(home.join(SWAP), b"occupied").unwrap();
    assert!(library.update_distribution("research-agent", false).is_err());
    assert_eq!(fs::read(home.join(SWAP)).unwrap(), b"occupied");
    fs::remove_file(home.join(SWAP)).unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _lock = fs::OpenOptions::new().read(true).share_mode(0)
            .open(home.join("skills/arxiv/references/guide.md")).unwrap();
        assert!(library.update_distribution("research-agent", false).is_err());
        assert_eq!(fs::read(&guide).unwrap(), before);
        assert_eq!(Manifest::read(&home).unwrap().unwrap().version, "1.0.0");
    }
    write_files(&source, &[("skills/arxiv/references/new.md", "new")]);
    fs::create_dir(home.join("skills/arxiv/references/new.md")).unwrap();
    assert!(library.update_distribution("research-agent", false).is_err());
    assert_eq!(fs::read(guide).unwrap(), before);
    assert_eq!(Manifest::read(&home).unwrap().unwrap().version, "1.0.0");
}

#[test]
fn retry_recovers_a_complete_skill_at_each_publish_boundary() {
    for phase in ["staged", "retired", "published", "no-guide"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("store");
        let source = directory(tmp.path(), "source");
        authored(&source);
        let library = Library::open(&root).unwrap();
        install(&library, &source);
        let home = library.profile_path("research-agent").unwrap();
        let key = "skills/arxiv";
        let mine = "skills/arxiv/references/local.md";
        write_files(&home, &[(mine, "mine")]);
        authored_second(&source);
        let mut manifest = Manifest::read(&home).unwrap().unwrap();
        let mut report = Report::default();
        let steps = plan(&source, &manifest.owned_roots(), &mut report).unwrap();
        let mut skills = prepare_skills(&home, &steps, &mut manifest, &mut report).unwrap();
        let stage = skills.pop().unwrap().stage.keep();
        if phase != "staged" {
            let backup = home.join(SWAP);
            fs::create_dir(&backup).unwrap();
            fs::write(backup.join("target"), key).unwrap();
            if phase == "no-guide" { fs::remove_file(home.join(key).join(SKILL_FILE)).unwrap(); }
            fs::rename(home.join(key), backup.join("tree")).unwrap();
            if phase == "published" {
                fs::rename(stage.join("tree"), home.join(key)).unwrap();
            }
        }
        drop(library);
        let library = Library::open(&root).unwrap();
        let report = library.update_distribution("research-agent", false).unwrap();
        assert!(report.review.is_empty(), "{phase}");
        assert_eq!(fs::read_to_string(home.join(mine)).unwrap(), "mine");
        assert!(fs::read_to_string(home.join(key).join(SKILL_FILE)).unwrap().contains("and cite"));
        assert!(!home.join("skills/arxiv/references/guide.md").exists());
        assert!(!home.join(SWAP).exists());
    }
}

#[test]
fn managed_bundle_refresh_requires_a_matching_import_and_an_explicit_decision() {
    for (approve, early) in [(false, false), (true, false), (true, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("store");
        let source = directory(tmp.path(), "source");
        authored(&source);
        let guide = "---\nname: arxiv\ndescription: Research papers\n---\nSearch";
        let next = format!("{guide} and cite");
        write_files(&source, &[("skills/arxiv/SKILL.md", guide)]);
        let library = Library::open(&root).unwrap();
        install(&library, &source);
        let home = library.profile_path("research-agent").unwrap();
        let store = Store::new(&home);
        let id = "plugin/papers/arxiv";
        mercury_engine::skill_catalog::put_documents(&home, "plugin/papers/",
            vec![(id.into(), "plugin guide".into())]).unwrap();
        let catalog = home.join("desktop-skills.json");
        let owned = fs::read(&catalog).unwrap();
        let put = |path: &str, content: &str| FileEdit::Put { path: path.into(), content: content.into() };
        let reference = "references/guide.md";
        let mine = "references/local.md";
        let import = Operation {
            name: "arxiv".into(), action: SkillAction::Create, expected_revision: None,
            files: vec![put(SKILL_FILE, guide), put(reference, "local edit"), put(mine, "mine")],
        };
        let origin = ProposalSource { origin: ProposalOrigin::ProfileImport, session_id: None };
        let create = store.propose_from(vec![import], origin).unwrap();
        store.resolve(&create.id, &create.revision, true).unwrap();
        let old = fs::read(home.join(MANIFEST_FILE)).unwrap();
        write_files(&source, &[("skills/arxiv/SKILL.md", &next), ("skills/arxiv/references/guide.md", "new")]);
        let cron = home.join("cron/jobs.json");
        let untouched = fs::read(&cron).unwrap();
        write_files(&source, &[("skills/arxiv/README.md", "unsupported"), ("cron/jobs.json", &JOB.replace("Summarize", "changed"))]);
        assert!(library.update_distribution("research-agent", false).is_err());
        assert_eq!(fs::read(&cron).unwrap(), untouched);
        fs::remove_file(source.join("skills/arxiv/README.md")).unwrap();
        let report = library.update_distribution("research-agent", false).unwrap();
        assert_eq!(report.managed_reviews.len(), 1);
        // Retry after the swap and review commit but before the manifest write.
        fs::write(home.join(MANIFEST_FILE), &old).unwrap();
        if early {
            let review = store.review(&report.managed_reviews[0]).unwrap();
            store.resolve(&review.id, &review.revision, true).unwrap();
        }
        drop(library);
        let library = Library::open(&root).unwrap();
        let retry = library.update_distribution("research-agent", false).unwrap();
        if early {
            assert!(retry.managed_reviews.is_empty());
            write_files(&source, &[("skills/arxiv/SKILL.md", &format!("{next} again"))]);
            let later = library.update_distribution("research-agent", false).unwrap();
            assert_eq!(later.managed_reviews.len(), 1);
            continue;
        }
        assert_eq!(retry.managed_reviews, report.managed_reviews);
        let store = Store::new(&home);
        assert_eq!(store.reviews().unwrap().len(), 1);
        let review = store.review(&report.managed_reviews[0]).unwrap();
        assert_eq!(review.changes[0].changed_files.len(), 2);
        assert_eq!(store.read_snapshot("arxiv").unwrap().files[reference], "local edit");
        if approve {
            write_files(&source, &[("skills/arxiv/SKILL.md", &format!("{next} again"))]);
            let pending = library.update_distribution("research-agent", false).unwrap();
            assert_eq!(pending.managed_reviews, report.managed_reviews);
        }
        store.resolve(&review.id, &review.revision, approve).unwrap();
        let saved = Store::new(&home).read_snapshot("arxiv").unwrap();
        assert_eq!(saved.skill.origin, "profile_import");
        assert_eq!(saved.files[SKILL_FILE], if approve { next.as_str() } else { guide });
        assert_eq!(saved.files[reference], if approve { "new" } else { "local edit" });
        assert_eq!(saved.files[mine], "mine");
        if approve {
            let edit = Operation {
                name: "arxiv".into(), action: SkillAction::Edit, expected_revision: Some(saved.skill.revision),
                files: vec![put(reference, "new local edit")],
            };
            let manual = store.propose(vec![edit]).unwrap();
            store.resolve(&manual.id, &manual.revision, true).unwrap();
        }
        if !approve {
            assert!(library.update_distribution("research-agent", true).unwrap().managed_reviews.is_empty());
            write_files(&source, &[("skills/arxiv/SKILL.md", &format!("{next} again"))]);
        }
        let newer = library.update_distribution("research-agent", true).unwrap();
        assert_eq!(newer.managed_reviews.len(), 1);
        let latest = store.review(&newer.managed_reviews[0]).unwrap();
        assert_ne!(latest.id, review.id);
        store.resolve(&latest.id, &latest.revision, false).unwrap();
        store.set_protected("arxiv", store.read_snapshot("arxiv").unwrap().skill.revision, true).unwrap();
        write_files(&source, &[("skills/arxiv/references/guide.md", "newer")]);
        library.update_distribution("research-agent", true).unwrap();
        assert!(store.reviews().unwrap().is_empty());
        assert_eq!(fs::read(&catalog).unwrap(), owned);
    }
}

#[test]
fn a_declared_reference_keeps_a_local_file_even_without_an_old_fingerprint() {
    let tmp = tempfile::tempdir().unwrap();
    let source = directory(tmp.path(), "source");
    authored(&source);
    let library = Library::open(tmp.path().join("store")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    let file = "skills/arxiv/references/local.md";
    write_files(&home, &[(file, "mine")]);
    write_files(&source, &[(file, "author"), (MANIFEST_FILE,
        &format!("name: research-agent\nversion: 2.0.0\ndistribution_owned: [{file}]\n"))]);
    let report = library.update_distribution("research-agent", true).unwrap();
    assert_eq!(report.review, [file]);
    assert_eq!(fs::read_to_string(home.join(file)).unwrap(), "mine");
}

#[test]
fn a_late_edit_or_addition_restores_the_retired_copy() {
    for (file, direct) in [("skills/arxiv/references/guide.md", false), ("skills/arxiv/references/mine.md", false),
        ("skills/arxiv/references/guide.md", true), ("skills/arxiv/references/mine.md", true)] {
        let tmp = tempfile::tempdir().unwrap();
        let source = directory(tmp.path(), "source");
        authored(&source);
        let library = Library::open(tmp.path().join("store")).unwrap();
        install(&library, &source);
        let home = library.profile_path("research-agent").unwrap();
        authored_second(&source);
        let mut manifest = Manifest::read(&home).unwrap().unwrap();
        let mut report = Report::default();
        let steps = plan(&source, &manifest.owned_roots(), &mut report).unwrap();
        let steps = if direct {
            write_files(&source, &[(file, "new")]);
            plan(&source, &[file.to_owned()], &mut report).unwrap()
        } else { steps };
        let mut skills = prepare_skills(&home, &steps, &mut manifest, &mut report).unwrap();
        write_files(&home, &[(file, "late edit")]);
        assert!(skills.pop().unwrap().publish(&home).is_err());
        assert_eq!(fs::read_to_string(home.join(file)).unwrap(), "late edit");
        assert!(!home.join(SWAP).exists());
    }
}

#[test]
fn direct_file_publish_and_rollback_never_clobber_a_concurrent_file() {
    let tmp = tempfile::tempdir().unwrap();
    let retired = tempfile::Builder::new().prefix(SWAP).rand_bytes(0).tempdir_in(tmp.path()).unwrap();
    let old = retired.path().join("tree");
    let fresh = tmp.path().join("new");
    let dest = tmp.path().join("guide.md");
    fs::write(&old, "original").unwrap();
    fs::write(&fresh, "author").unwrap();
    fs::write(&dest, "late edit").unwrap();
    let before = local_tree(&old, "guide.md").unwrap();
    assert!(swap_in(&fresh, &dest, &old, retired, &before).is_err());
    assert_eq!(fs::read_to_string(dest).unwrap(), "late edit");
    assert_eq!(fs::read_to_string(old).unwrap(), "original");
}

#[test]
fn matching_an_unoffered_guide_does_not_accept_other_references() {
    let files = |guide: &str, reference: &str| Fingerprints::from([
        ("SKILL.md".into(), guide.into()), ("references/guide.md".into(), reference.into())
    ]);
    let mut state = ImportedSkill { accepted: files("A", "1"), ..Default::default() };
    state.reconcile("SKILL.md", &files("B", "1"), &files("B", "2"));
    assert_eq!(state.accepted, files("B", "1"));
}

#[test]
fn recovery_before_the_first_rename_keeps_the_live_reference() {
    let tmp = tempfile::tempdir().unwrap();
    let home = directory(tmp.path(), "home");
    let source = directory(tmp.path(), "source");
    let file = "skills/arxiv/references/guide.md";
    write_files(&source, &[(file, "new")]);
    write_files(&home, &[(file, "local")]);
    let steps = plan(&source, &[file.into()], &mut Report::default()).unwrap();
    let backup = directory(&home, SWAP);
    write_files(&backup, &[("target", file)]);

    recover_skill(&home, &steps).unwrap();
    assert_eq!(fs::read_to_string(home.join(file)).unwrap(), "local");
    assert!(!backup.exists());
}

#[test]
fn editing_a_restored_reference_leaves_the_recovery_backup_unchanged() {
    assert_independent_backup(false);
}

#[test]
fn retry_after_linked_rollback_detaches_the_retired_file() {
    assert_independent_backup(true);
}

fn assert_independent_backup(already_linked: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let home = directory(tmp.path(), "home");
    let source = directory(tmp.path(), "source");
    let file = "skills/arxiv/references/guide.md";
    write_files(&source, &[(file, "new")]);
    let steps = plan(&source, &[file.to_owned()], &mut Report::default()).unwrap();
    let backup = directory(&home, SWAP);
    write_files(&backup, &[("target", file), ("tree", "retired")]);
    fs::create_dir_all(home.join(file).parent().unwrap()).unwrap();
    if already_linked { fs::hard_link(backup.join("tree"), home.join(file)).unwrap(); }
    recover_skill(&home, &steps).unwrap();
    assert_eq!(fs::read_to_string(home.join(file)).unwrap(), "retired");
    assert!(!backup.exists());
    fs::write(home.join(file), "after recovery").unwrap();
    let saved = fs::read_dir(&home).unwrap().map(|entry| entry.unwrap())
        .find(|entry| entry.file_name().to_string_lossy().starts_with(".recovered-skill-")).unwrap();
    assert_eq!(fs::read_to_string(saved.path().join("backup/tree")).unwrap(), "retired");
}

#[test]
fn recovery_requires_the_exact_planned_skill() {
    let tmp = tempfile::tempdir().unwrap();
    let home = directory(tmp.path(), "home");
    let source = directory(tmp.path(), "source");
    let file = "skills/arxiv/references/guide.md";
    write_files(&source, &[(file, "new"), ("config.yaml", "model: demo")]);
    let steps = plan(&source, &[file.into(), "config.yaml".into()], &mut Report::default()).unwrap();
    let backup = directory(&home, SWAP);
    fs::create_dir_all(home.join(file).parent().unwrap()).unwrap();
    for target in ["skills/other/references/guide.md", "config.yaml"] {
        write_files(&backup, &[("target", target), ("tree", "retired")]);
        let error = recover_skill(&home, &steps).unwrap_err();
        assert!(error.to_string().contains("does not match the distribution"));
        assert_eq!(fs::read_to_string(backup.join("tree")).unwrap(), "retired");
        assert!(!home.join(file).exists());
        assert!(!home.join("config.yaml").exists());
    }
}

#[test]
fn a_reference_only_approval_advances_the_baseline_without_claiming_local_edits() {
    let files = |reference: &str, other: &str| Fingerprints::from([
        ("SKILL.md".into(), "same".into()),
        ("references/guide.md".into(), reference.into()),
        ("references/other.md".into(), other.into()),
    ]);
    let mut state = ImportedSkill {
        accepted: files("first", "original"),
        offered: files("second", "original"),
        ..Default::default()
    };
    state.reconcile("SKILL.md", &files("second", "local"), &files("third", "original"));
    assert_eq!(state.accepted, files("second", "original"));
}
