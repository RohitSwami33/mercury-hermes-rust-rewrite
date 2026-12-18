use super::*;
use super::tests::listed;

#[test]
fn a_refused_delete_is_shown_as_delete_incomplete_until_retried() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    fs::write(work.path.join("preserved-note.txt"), "keep me").unwrap();
    fs::write(work.path.join("gone.txt"), "going").unwrap();
    // Destructive cleanup is refused partway: one file goes, the note stays.
    let refused = library.delete_profile_with_cleanup("work", |home| {
        fs::remove_file(home.join("gone.txt")).unwrap();
        anyhow::bail!("cleanup refused")
    });
    let error = refused.unwrap_err();
    assert!(error.to_string().contains("did not finish"), "the refusal names the unfinished deletion: {error:#}");
    assert_eq!(fs::read(delete_record_path(dir.path(), "work")).unwrap(), b"incomplete\n", "the record went down before the destructive step and stays incomplete");
    assert_eq!(fs::read_to_string(work.path.join("preserved-note.txt")).unwrap(), "keep me", "remaining files are preserved");
    let all = library.profiles().unwrap();
    assert!(all[0].name == "default" && !all[0].delete_incomplete, "the default profile is untouched");
    let shown = all.iter().find(|profile| profile.name == "work").unwrap();
    assert!(shown.delete_incomplete, "the registry shows the profile as delete incomplete, not normal");
    assert!(Library { root: work.path.clone(), identity: None }.profile_delete_incomplete("work"), "a named library answers from its registry");
    let open = Library::open(&work.path).unwrap_err();
    assert!(open.to_string().contains("did not finish"), "ordinary startup refuses the remnants: {open:#}");
    let create = library.create_profile("work").unwrap_err();
    assert!(create.to_string().contains("did not finish"), "same-name creation names the unfinished deletion: {create:#}");
    let rename = library.rename_profile("work", "office").unwrap_err();
    assert!(rename.to_string().contains("did not finish"), "renaming the remnants is refused: {rename:#}");
    assert_eq!(read_delete_state(dir.path(), "work"), Some(DeleteState::Incomplete), "the refused rename leaves the record as it is");
    assert!(!library.profile_path("office").unwrap().exists());
    let soul = library.set_profile_soul("work", "edited", None).unwrap_err();
    assert!(soul.to_string().contains("did not finish"), "editing the remnants is refused: {soul:#}");
    // The explicit finish operation is deleting again, under the same registry lock.
    library.delete_profile("work").unwrap();
    assert!(!work.path.exists() && !delete_record_path(dir.path(), "work").exists(), "the retry removes the leftovers and their record");
    assert_eq!(listed(&library), ["default"]);
    library.create_profile("work").unwrap();
    assert!(!library.profiles().unwrap()[1].delete_incomplete, "deliberate reuse of the name starts a normal profile");
}

#[test]
fn only_a_finished_delete_record_lets_create_replace_the_leftovers() {
    // (record bytes, directory starts empty, expected): a retry rewrites the record in place, so
    // a stop in between leaves an empty or torn record that must keep the leftovers refused; and
    // even a finished record proves nothing about a nonempty directory, which may be a
    // replacement profile that claimed the freed name while the record lingered.
    let cases: &[(&[u8], bool, &str)] = &[
        (b"", false, "incomplete"), (b"incom", false, "incomplete"), (b"incomplete\n", false, "incomplete"),
        (b"deleted\n", false, "exists"), (b"deleted\r\n", false, "exists"), (b"deleted\n", true, "replaced"),
    ];
    for (record, empty, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        if !empty { fs::write(work.path.join("preserved-note.txt"), "keep me").unwrap(); }
        // A provably empty shell holds nothing: creation records an identity file, so the fixture
        // removes it to hand the retry the empty folder a finished deletion leaves.
        else { fs::remove_file(work.path.join(mercury_engine::profile_home::IDENTITY_FILE)).unwrap(); }
        fs::write(delete_record_path(dir.path(), "work"), record).unwrap();
        let created = library.create_profile("work");
        match *expected {
            "replaced" => {
                created.unwrap();
                assert!(!delete_record_path(dir.path(), "work").exists(), "creating under a finished record clears it");
                assert_eq!(listed(&library), ["default", "work"]);
            }
            "exists" => {
                let error = created.unwrap_err();
                assert_eq!(error.to_string(), "A profile with that name already exists", "a nonempty directory is refused intact, record {record:?}: {error:#}");
                assert_eq!(fs::read_to_string(work.path.join("preserved-note.txt")).unwrap(), "keep me", "the directory may be a replacement profile; nothing is removed");
                assert!(!delete_record_path(dir.path(), "work").exists(), "the finished record is retired by the refusal");
            }
            _ => {
                let error = created.unwrap_err();
                assert!(error.to_string().contains("did not finish"), "record {record:?} keeps the leftovers refused: {error:#}");
                assert_eq!(fs::read_to_string(work.path.join("preserved-note.txt")).unwrap(), "keep me");
            }
        }
    }
    // A record that cannot be read at all keeps them too.
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    fs::write(work.path.join("preserved-note.txt"), "keep me").unwrap();
    fs::create_dir(delete_record_path(dir.path(), "work")).unwrap();
    let error = library.create_profile("work").unwrap_err();
    assert!(error.to_string().contains("did not finish"), "an unreadable record is not a finished delete: {error:#}");
    assert_eq!(fs::read_to_string(work.path.join("preserved-note.txt")).unwrap(), "keep me");
}

#[test]
fn a_finished_record_retired_by_rename_and_import_protects_the_replacement_profile() {
    // Rename claims the freed name first: the finished record is retired with the publish, so a
    // later duplicate create refuses instead of removing the renamed profile as the old shell.
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    fs::write(work.path.join("marker.txt"), "the renamed profile").unwrap();
    write_delete_state(dir.path(), "office", DeleteState::Finished).unwrap();
    library.rename_profile("work", "office").unwrap();
    assert!(!delete_record_path(dir.path(), "office").exists(), "the rename retires the finished record it publishes over");
    let error = library.create_profile("office").unwrap_err();
    assert_eq!(error.to_string(), "A profile with that name already exists");
    assert_eq!(fs::read_to_string(library.profile_path("office").unwrap().join("marker.txt")).unwrap(), "the renamed profile", "the replacement profile is untouched");

    // Import claims the freed name the same way.
    let source_dir = tempfile::tempdir().unwrap();
    let source = Library::open(source_dir.path()).unwrap();
    source.create_profile("imported").unwrap();
    let archive = source_dir.path().join("imported.tar.gz");
    source.export_profile("imported", &archive).unwrap();
    let target_dir = tempfile::tempdir().unwrap();
    let target = Library::open(target_dir.path()).unwrap();
    write_delete_state(target_dir.path(), "imported", DeleteState::Finished).unwrap();
    assert_eq!(target.import_profile(&archive).unwrap(), "imported");
    assert!(!delete_record_path(target_dir.path(), "imported").exists(), "the import retires the finished record it publishes over");
    assert!(target.create_profile("imported").is_err(), "a duplicate create refuses instead of replacing the imported profile");
    assert!(target.profile_path("imported").unwrap().is_dir());
}

#[test]
fn an_incomplete_deletion_without_a_directory_is_listed_until_finished() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    let _ = library.delete_profile_with_cleanup("work", |_home| anyhow::bail!("cleanup refused"));
    assert_eq!(listed(&library), ["default", "work"], "a directory and its record list the profile once");
    // The removal lands and the record never finishes: no directory remains to list.
    fs::remove_dir_all(&work.path).unwrap();
    // A finished record with no directory lists nothing: only the incomplete one is pending.
    write_delete_state(dir.path(), "office", DeleteState::Finished).unwrap();
    assert_eq!(listed(&library), ["default", "work"], "the pending deletion stays listed for recovery");
    let shown = library.profiles().unwrap().into_iter().find(|profile| profile.name == "work").unwrap();
    assert!(shown.delete_incomplete && !shown.path.exists());
    assert!(library.create_profile("work").unwrap_err().to_string().contains("did not finish"));
    assert!(Library::open(&work.path).is_err(), "opening the absent remnant refuses");
    assert!(!work.path.exists(), "the refused open creates nothing inside the remnant");
    library.delete_profile("work").unwrap();
    assert_eq!(listed(&library), ["default"], "finishing clears the listing");
    library.create_profile("work").unwrap();
}

#[cfg(windows)]
#[test]
fn a_missing_incomplete_profile_is_refused_before_its_folder_is_recreated() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    let _ = library.delete_profile_with_cleanup("work", |_home| anyhow::bail!("cleanup refused"));
    fs::remove_dir_all(&work.path).unwrap();
    // Equivalent spellings of the existing parent (and of the missing folder itself): only a
    // check that resolves the existing parent can refuse before recreating the folder.
    for spelling in [dir.path().join("PROFILES").join("work"), library.profiles_dir().join("WORK")] {
        assert!(!spelling.exists(), "{spelling:?} starts missing");
        let error = Library::open(&spelling).unwrap_err();
        assert!(error.to_string().contains("did not finish"), "refused before creation: {error:#}");
        assert!(!work.path.exists(), "the refused open recreates no folder");
    }
    library.delete_profile("work").unwrap();
}

#[cfg(unix)]
#[test]
fn a_missing_incomplete_profile_is_refused_before_its_folder_is_recreated() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    let _ = library.delete_profile_with_cleanup("work", |_home| anyhow::bail!("cleanup refused"));
    fs::remove_dir_all(&work.path).unwrap();
    // The parent reached through a link: lexically not this store's profiles folder, the same
    // folder once the existing parent is resolved.
    let link_root = dir.path().join("linkroot");
    symlink(dir.path(), &link_root).unwrap();
    let spelling = link_root.join("profiles/work");
    assert!(!spelling.exists());
    let error = Library::open(&spelling).unwrap_err();
    assert!(error.to_string().contains("did not finish"), "refused before creation: {error:#}");
    assert!(!work.path.exists(), "the refused open recreates no folder");
    library.delete_profile("work").unwrap();
}

#[cfg(windows)]
#[test]
fn an_equivalent_spelling_of_an_incomplete_profile_still_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    fs::write(work.path.join("preserved-note.txt"), "keep me").unwrap();
    let _ = library.delete_profile_with_cleanup("work", |_home| anyhow::bail!("cleanup refused"));
    assert!(Library::open(&work.path).is_err(), "the direct path refuses");
    // The same folder under a different-case spelling: lexically a default-shaped path, the
    // same folder once resolved. The resolved check refuses it too.
    let spelling = dir.path().join("PROFILES").join("WORK");
    let error = Library::open(&spelling).unwrap_err();
    assert!(error.to_string().contains("did not finish"), "the resolved profile is refused under any spelling: {error:#}");
    assert_eq!(fs::read_to_string(work.path.join("preserved-note.txt")).unwrap(), "keep me");
}

#[cfg(unix)]
#[test]
fn a_linked_spelling_of_an_incomplete_profile_still_refuses_to_open() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    fs::write(work.path.join("preserved-note.txt"), "keep me").unwrap();
    let _ = library.delete_profile_with_cleanup("work", |_home| anyhow::bail!("cleanup refused"));
    assert!(Library::open(&work.path).is_err(), "the direct path refuses");
    // The same folder reached through a link under another name: lexically a different profile
    // with no record, the same folder once resolved.
    let link = library.profiles_dir().join("linked");
    symlink(&work.path, &link).unwrap();
    let error = Library::open(&link).unwrap_err();
    assert!(error.to_string().contains("did not finish"), "the resolved profile is refused through a link: {error:#}");
    assert!(work.path.join("preserved-note.txt").is_file());
}

#[cfg(unix)]
#[test]
fn a_linked_record_path_is_never_followed() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    fs::write(work.path.join("preserved-note.txt"), "keep me").unwrap();
    let outside = dir.path().join("outside.txt");
    fs::write(&outside, b"deleted\n").unwrap();
    let record = delete_record_path(dir.path(), "work");
    symlink(&outside, &record).unwrap();
    assert_eq!(read_delete_state(dir.path(), "work"), Some(DeleteState::Incomplete), "a link at the record path is not read as a finished record");
    assert!(library.create_profile("work").unwrap_err().to_string().contains("did not finish"));
    assert_eq!(fs::read_to_string(work.path.join("preserved-note.txt")).unwrap(), "keep me");
    // Finishing the deletion publishes a regular record over the link, never through it.
    library.delete_profile("work").unwrap();
    assert_eq!(fs::read(&outside).unwrap(), b"deleted\n", "the linked file outside the registry is untouched");
    assert!(!record.exists(), "the finished delete cleared its record, link and all");
    assert!(!work.path.exists());
}

#[cfg(unix)]
#[test]
fn an_unreadable_record_file_counts_as_incomplete() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let record = delete_record_path(dir.path(), "work");
    fs::write(&record, b"deleted
").unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(read_delete_state(dir.path(), "work"), Some(DeleteState::Incomplete), "a record that cannot be read is not a finished delete");
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn a_record_failure_is_absent_only_when_the_record_is_gone() {
    let absent = std::io::Error::from(std::io::ErrorKind::NotFound);
    assert!(delete_record_absent(&absent), "NotFound is the one error that says the record is gone");
    assert_eq!(delete_read_failure(&absent), None, "a record that is not there reports no recorded deletion");
    // Both lookups share the rule, so a lookup that succeeds and a read that then fails with
    // NotFound also reports no record instead of an incomplete deletion.
    for kind in [std::io::ErrorKind::PermissionDenied, std::io::ErrorKind::UnexpectedEof, std::io::ErrorKind::Other] {
        let error = std::io::Error::from(kind);
        assert!(!delete_record_absent(&error), "only NotFound means the record is gone: {kind:?}");
        assert_eq!(delete_read_failure(&error), Some(DeleteState::Incomplete), "an unreadable record preserves the incomplete state: {kind:?}");
    }
}

#[test]
fn a_record_that_cannot_be_removed_reports_the_cleanup_as_unfinished() {
    let dir = tempfile::tempdir().unwrap();
    // A directory at the record path fails `remove_file` deterministically on every platform,
    // without relying on permission bits or a race.
    let record = delete_record_path(dir.path(), "work");
    fs::create_dir(&record).unwrap();
    let error = clear_delete_record(dir.path(), "work").expect_err("a record that stays behind is not a finished cleanup");
    assert!(!error.to_string().is_empty(), "the removal failure is reported, not swallowed");
    assert!(record.is_dir(), "the record that could not be removed is still there");
    // A record another pass already cleared is a finished cleanup, not a failure.
    clear_delete_record(dir.path(), "office").expect("a record that is already gone needs no removal");
    assert!(!delete_record_path(dir.path(), "office").exists());
}

#[test]
fn delete_record_bytes_name_their_state() {
    let dir = tempfile::tempdir().unwrap();
    write_delete_state(dir.path(), "work", DeleteState::Incomplete).unwrap();
    assert_eq!(fs::read(delete_record_path(dir.path(), "work")).unwrap(), b"incomplete\n");
    assert_eq!(read_delete_state(dir.path(), "work"), Some(DeleteState::Incomplete));
    write_delete_state(dir.path(), "work", DeleteState::Finished).unwrap();
    assert_eq!(fs::read(delete_record_path(dir.path(), "work")).unwrap(), b"deleted\n");
    assert_eq!(read_delete_state(dir.path(), "work"), Some(DeleteState::Finished));
    assert_eq!(read_delete_state(dir.path(), "office"), None, "no record, no recorded deletion");
    clear_delete_record(dir.path(), "office").unwrap();
    for (bytes, expected) in [
        (b"deleted".as_slice(), DeleteState::Finished),
        (b"deleted\n".as_slice(), DeleteState::Finished),
        (b"deleted\r\n".as_slice(), DeleteState::Finished),
        (b" deleted ".as_slice(), DeleteState::Finished),
        (b"".as_slice(), DeleteState::Incomplete),
        (b"incom".as_slice(), DeleteState::Incomplete),
        (b"incomplete\n".as_slice(), DeleteState::Incomplete),
        (b"deletedx".as_slice(), DeleteState::Incomplete),
        (b"DELETED".as_slice(), DeleteState::Incomplete),
        (b"deleted\nx".as_slice(), DeleteState::Incomplete),
        (&[0xff, 0xfe][..], DeleteState::Incomplete),
    ] {
        assert_eq!(delete_state_of(bytes), expected, "{bytes:?}");
    }
    // A record that is a directory cannot be read: incomplete, so its files are preserved.
    fs::create_dir(delete_record_path(dir.path(), "office")).unwrap();
    assert_eq!(read_delete_state(dir.path(), "office"), Some(DeleteState::Incomplete));
}

#[test]
fn a_finished_removal_whose_record_cannot_be_rewritten_says_how_to_finish() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    let record = delete_record_path(dir.path(), "work");
    // The removal lands, but rewriting the record as finished fails (a reader holds it, here a
    // directory stands in its place): the record stays incomplete and the error names the finish.
    let error = library.delete_profile_with_cleanup("work", |_home| {
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        Ok(())
    }).unwrap_err();
    assert!(error.to_string().contains("could not be recorded as finished"), "the failure is named: {error:#}");
    assert!(error.to_string().contains("finish it by deleting work again"), "the error says how to finish: {error:#}");
    assert!(!work.path.exists(), "the removal itself landed");
    assert_eq!(read_delete_state(dir.path(), "work"), Some(DeleteState::Incomplete));
    assert!(library.create_profile("work").unwrap_err().to_string().contains("did not finish"), "the name stays refused until finished");
    fs::remove_dir(&record).unwrap();
    fs::write(&record, b"incomplete
").unwrap();
    library.delete_profile("work").unwrap();
    assert!(!record.exists(), "deleting again finishes it");
    library.create_profile("work").unwrap();
}

#[test]
fn an_interrupted_delete_of_an_already_removed_profile_finishes_by_deleting_again() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    let _ = library.delete_profile_with_cleanup("work", |_home| anyhow::bail!("cleanup refused"));
    // The removal lands and the process stops before the record is finished.
    fs::remove_dir_all(&work.path).unwrap();
    library.delete_profile("work").unwrap();
    assert!(!delete_record_path(dir.path(), "work").exists(), "deleting again clears the record of the landed removal");
    assert!(library.delete_profile("ghost").is_err(), "a missing profile with no record keeps its refusal");
    library.create_profile("work").unwrap();
}

#[test]
fn a_rename_refuses_a_name_whose_deletion_did_not_finish() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    write_delete_state(dir.path(), "office", DeleteState::Incomplete).unwrap();
    let error = library.rename_profile("work", "office").unwrap_err();
    assert!(error.to_string().contains("did not finish"), "the destination name's unfinished deletion is named: {error:#}");
    assert!(work.path.is_dir() && !library.profile_path("office").unwrap().exists(), "nothing moved");
    assert_eq!(read_delete_state(dir.path(), "office"), Some(DeleteState::Incomplete), "the refused rename leaves the record as it is");
    library.delete_profile("office").unwrap();
    library.rename_profile("work", "office").unwrap();
    assert!(library.profile_path("office").unwrap().is_dir(), "once finished, the name takes the rename");
}

#[test]
fn an_import_under_a_name_whose_deletion_did_not_finish_is_refused() {
    let source_dir = tempfile::tempdir().unwrap();
    let source = Library::open(source_dir.path()).unwrap();
    source.create_profile("work").unwrap();
    let archive = source_dir.path().join("work.tar.gz");
    source.export_profile("work", &archive).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    write_delete_state(dir.path(), "work", DeleteState::Incomplete).unwrap();
    let error = library.import_profile(&archive).unwrap_err();
    assert!(error.to_string().contains("did not finish"), "the import names the unfinished deletion: {error:#}");
    assert!(!library.profile_path("work").unwrap().exists(), "nothing is published over the leftovers");
    library.delete_profile("work").unwrap();
    assert_eq!(library.import_profile(&archive).unwrap(), "work", "once finished, the same archive imports");
}

#[test]
fn a_stray_record_does_not_stop_the_default_profile_opening() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("outer").join("home");
    let library = Library::open(&home).unwrap();
    // A record naming default at either candidate registry location: the default profile has no
    // deletion to finish, so it opens and lists as itself.
    fs::write(dir.path().join("profile-delete-default"), b"incomplete\n").unwrap();
    fs::write(dir.path().join("outer").join("profile-delete-default"), b"incomplete\n").unwrap();
    Library::open(&home).unwrap();
    assert!(!library.profiles().unwrap()[0].delete_incomplete);
    assert!(library.delete_profile("default").is_err());
}

#[cfg(windows)]
#[test]
fn a_held_file_refuses_the_removal_and_keeps_the_profile_delete_incomplete() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let work = library.create_profile("work").unwrap();
    fs::write(work.path.join("preserved-note.txt"), "keep me").unwrap();
    let _held = fs::OpenOptions::new().create_new(true).write(true).share_mode(0).open(work.path.join("held.txt")).unwrap();
    assert!(library.delete_profile("work").is_err(), "the removal is refused while a file inside is held open");
    assert!(work.path.is_dir(), "the folder is still there");
    let shown = library.profiles().unwrap().into_iter().find(|profile| profile.name == "work").unwrap();
    assert!(shown.delete_incomplete, "the registry shows the refused removal as delete incomplete");
    assert!(Library::open(&work.path).is_err(), "ordinary startup refuses the remnants");
    assert!(library.create_profile("work").unwrap_err().to_string().contains("did not finish"));
    drop(_held);
    library.delete_profile("work").unwrap();
    assert!(!work.path.exists(), "once released, deleting again finishes it");
}

#[test]
fn a_note_editor_cannot_write_through_to_a_recreated_profile() -> anyhow::Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let registry = Library::open(dir.path())?;
    let work = registry.create_profile("work")?.path;
    let editor = Library::open(&work)?;
    let list = json!({"action":"list","target":"user"});
    use mercury_engine::memory::review::manage;
    let page = manage(&editor, false, &list)?;
    assert_eq!(page["total"], 0);
    registry.delete_profile("work")?;
    let replacement = Library::open(registry.create_profile("work")?.path)?;
    let add = json!({"action":"add","target":"user","content":"first profile",
        "expected_revision":page["revision"]});
    let error = manage(&editor, false, &add).unwrap_err();
    assert!(format!("{error:#}").contains("created again"), "{error:#}");
    assert_eq!(manage(&replacement, false, &list)?["total"], 0);
    Ok(())
}
