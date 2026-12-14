use super::*;
use std::{fs, path::Path};

fn put(root: &Path, name: &str, bytes: usize) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![1; bytes]).unwrap();
}

fn directory(path: &Path) -> Dir {
    Dir::open_ambient_dir(path, ambient_authority()).unwrap()
}

#[test]
fn managed_files_are_disjoint_and_workspace_and_other_profile_data_are_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (name, bytes) in [
        ("mercury.db", 1),
        ("mercury.db-wal", 2),
        ("mercury.db-shm", 3),
        ("mercury.db-journal", 4),
        ("sessions/a/attachments/nested/photo", 11),
        ("sessions/a/draft.txt", 13),
        ("sessions/b/usage.jsonl", 17),
        ("sessions/b/upstream-source.json", 23),
        ("gateway-views/g/sessions/a/draft.txt", 29),
        ("uploads/teams-id", 31),
        ("sessions/a/workspace/data", 900),
        ("sessions/a/project/file", 900),
        ("profiles/other/mercury.db", 900),
        ("gateway-views/g/sessions/a/workspace/script", 900),
        ("providers/account", 900),
        ("mercury.db.before-sqlite", 900),
        ("uploads/group/web-nested", 900),
    ] {
        put(root, name, bytes);
    }
    let report = scan(&directory(root), SystemTime::now(), ENTRY_LIMIT);
    assert!(!report.partial);
    assert_eq!(
        report.database,
        StorageTally {
            files: 4,
            bytes: 10
        }
    );
    assert_eq!(
        report.attachments,
        StorageTally {
            files: 1,
            bytes: 11
        }
    );
    assert_eq!(
        report.ledgers,
        StorageTally {
            files: 1,
            bytes: 17
        }
    );
    assert_eq!(
        report.session_files,
        StorageTally {
            files: 2,
            bytes: 36
        }
    );
    assert_eq!(
        report.gateway_views,
        StorageTally {
            files: 1,
            bytes: 29
        }
    );
    assert_eq!(
        report.uploads,
        StorageTally {
            files: 1,
            bytes: 31
        }
    );
    assert_eq!(
        report.total(),
        StorageTally {
            files: 10,
            bytes: 134
        }
    );
    assert_eq!(
        fs::read(root.join("sessions/a/workspace/data")).unwrap(),
        vec![1; 900]
    );
}

#[test]
fn unrelated_uploads_never_need_a_timestamp_and_missing_times_are_reported() {
    let now = SystemTime::now();
    assert!(!expired_web_upload(OsStr::new("teams-id"), now, || unreachable!()).unwrap());
    assert!(
        expired_web_upload(OsStr::new("web-id"), now, || {
            Err(std::io::ErrorKind::PermissionDenied.into())
        })
        .is_err()
    );
}

#[test]
fn eligible_uploads_are_a_subset_and_only_strictly_older_web_files_qualify() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let second = Duration::from_secs(1);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let cutoff = now - Duration::from_secs(604_800);
    for (name, modified, size) in [
        ("web-old", cutoff - second, 3),
        ("web-exact", cutoff, 5),
        ("web-new", cutoff + second, 7),
        ("web-future", now + second, 11),
        ("teams-other", cutoff - second, 13),
        ("web", cutoff - second, 17),
    ] {
        let path = format!("uploads/{name}");
        put(root, &path, size);
        fs::File::options()
            .write(true)
            .open(root.join(path))
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    let report = scan(&directory(root), now, ENTRY_LIMIT);
    assert_eq!(report.expired_uploads, StorageTally { files: 1, bytes: 3 });
    assert_eq!(
        report.uploads,
        StorageTally {
            files: 6,
            bytes: 56
        }
    );
    assert_eq!(report.total(), report.uploads);
    assert_eq!(fs::read(root.join("uploads/web-old")).unwrap(), [1; 3]);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    assert!(!report.partial);
}

#[test]
fn budget_and_depth_limits_return_partial_totals_without_dropping_known_sizes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = directory(root);
    assert_eq!(scan(&dir, SystemTime::now(), 0), ProfileStorage::default());
    put(root, "mercury.db", 19);
    put(root, "uploads/first", 7);
    put(root, "uploads/second", 7);
    let part = scan(&dir, SystemTime::now(), 1);
    assert!(part.partial);
    assert_eq!(
        part.total(),
        StorageTally {
            files: 2,
            bytes: 26
        }
    );
    assert!(!scan(&dir, SystemTime::now(), 2).partial);
    let path = format!("gateway-views/{}", "a/".repeat(DEPTH_LIMIT - 1));
    put(root, &format!("{path}ok"), 11);
    assert!(!scan(&dir, SystemTime::now(), ENTRY_LIMIT).partial);
    put(root, &format!("{path}extra/ignored"), 101);
    let part = scan(&dir, SystemTime::now(), ENTRY_LIMIT);
    assert!(part.partial);
    assert_eq!(
        part.total(),
        StorageTally {
            files: 4,
            bytes: 44
        }
    );
}

#[cfg(unix)]
#[test]
fn links_to_other_profiles_and_cycles_are_skipped() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "profiles/neighbour/data", 4096);
    put(root, "sessions/a/draft.txt", 3);
    symlink(
        root.join("profiles/neighbour"),
        root.join("sessions/a/attachments"),
    )
    .unwrap();
    symlink(
        root.join("profiles/neighbour/data"),
        root.join("mercury.db"),
    )
    .unwrap();
    symlink(root, root.join("gateway-views")).unwrap();
    symlink(
        root.join("profiles/neighbour/data"),
        root.join("sessions/a/usage.jsonl"),
    )
    .unwrap();
    let result = scan(&directory(root), SystemTime::now(), ENTRY_LIMIT);
    assert!(result.partial);
    assert_eq!(result.total(), StorageTally { files: 1, bytes: 3 });
}

#[test]
fn the_library_rejects_a_profile_recreated_under_the_same_name() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = Library::open(tmp.path()).unwrap();
    let home = registry.create_profile("studio").unwrap().path;
    let old = Library::open(&home).unwrap();
    put(&home, "sessions/chat/attachments/a", 5);
    assert_eq!(old.storage_usage().unwrap().attachments.bytes, 5);
    assert_eq!(registry.storage_usage().unwrap().attachments.bytes, 0);
    registry.delete_profile("studio").unwrap();
    assert!(old.storage_usage().is_err());
    let new = registry.create_profile("studio").unwrap();
    assert_eq!(home, new.path);
    assert!(old.storage_usage().is_err());
    assert_eq!(
        Library::open(&home)
            .unwrap()
            .storage_usage()
            .unwrap()
            .attachments
            .bytes,
        0
    );
}

#[test]
fn totals_saturate_and_do_not_include_the_expired_subset_twice() {
    let mut report = ProfileStorage::default();
    report.uploads.include(u64::MAX);
    report.uploads.include(42);
    report.attachments.include(99);
    report.expired_uploads.include(12);
    assert_eq!(
        report.total(),
        StorageTally {
            files: 3,
            bytes: u64::MAX
        }
    );
}

#[test]
fn missing_entries_are_optional_but_failed_inspections_and_wrong_kinds_are_partial() {
    let tmp = tempfile::tempdir().unwrap();
    put(tmp.path(), "uploads", 5);
    fs::create_dir(tmp.path().join("mercury.db")).unwrap();
    let root = directory(tmp.path());
    let mut check = Scan {
        report: ProfileStorage::default(),
        now: SystemTime::now(),
        remaining: ENTRY_LIMIT,
    };
    assert!(
        check
            .root_entry(root.symlink_metadata("sessions"), Metadata::is_dir)
            .is_none()
    );
    assert!(!check.report.partial);
    for error in [ErrorKind::PermissionDenied, ErrorKind::NotADirectory] {
        check.report.partial = false;
        assert!(
            check
                .root_entry(Err(error.into()), Metadata::is_dir)
                .is_none()
        );
        assert!(check.report.partial);
    }
    check.report.partial = false;
    assert!(
        check
            .root_entry(root.symlink_metadata("uploads"), Metadata::is_dir)
            .is_none()
    );
    assert!(check.report.partial);
    check.report.partial = false;
    assert!(
        check
            .root_entry(root.symlink_metadata("mercury.db"), Metadata::is_file)
            .is_none()
    );
    assert!(check.report.partial);
    let report = scan(&root, SystemTime::now(), ENTRY_LIMIT);
    assert!(report.partial);
    assert_eq!(report.total(), StorageTally::default());
}

#[cfg(unix)]
#[test]
fn replacing_a_checked_upload_directory_with_a_sibling_link_is_partial() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("draft.txt"), b"private draft").unwrap();
    for area in [Area::Uploads, Area::SessionUploads] {
        let uploads = tmp.path().join("uploads");
        std::fs::create_dir(&uploads).unwrap();
        let mut check = Scan {
            report: ProfileStorage::default(),
            now: SystemTime::now(),
            remaining: ENTRY_LIMIT,
        };
        assert!(
            check
                .root_entry(root.symlink_metadata("uploads"), Metadata::is_dir)
                .is_some()
        );
        std::fs::rename(&uploads, tmp.path().join("original")).unwrap();
        symlink("workspace", &uploads).unwrap();
        check.descend(&root, OsStr::new("uploads"), area, 1);
        assert!(check.report.partial);
        assert_eq!(check.report.total().bytes, 0);
        assert_eq!(check.remaining, ENTRY_LIMIT);
        std::fs::remove_file(&uploads).unwrap();
        std::fs::remove_dir(tmp.path().join("original")).unwrap();
    }
}

#[test]
fn session_uploads_and_governed_receipts_count_without_web_expiry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(root, "sessions/a/uploads/teams-review", 13);
    put(
        root,
        "sessions/a/governed-memory-context/results/receipt",
        17,
    );
    put(root, "sessions/a/workspace/ignored", 900);
    put(root, "sessions/a/unknown/ignored", 900);
    let measure = || scan(&directory(root), SystemTime::now(), ENTRY_LIMIT);
    let report = measure();
    assert_eq!(
        report.uploads,
        StorageTally {
            files: 1,
            bytes: 13
        }
    );
    assert_eq!(
        report.session_files,
        StorageTally {
            files: 1,
            bytes: 17
        }
    );
    assert_eq!(report.total().bytes, 30);
    assert!(!report.partial);

    let web = "sessions/a/uploads/web-old";
    put(root, web, 7);
    fs::OpenOptions::new()
        .write(true)
        .open(root.join(web))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();
    let report = measure();
    assert_eq!(report.uploads.bytes, 20);
    assert_eq!(report.expired_uploads.files, 0);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../workspace", root.join("sessions/a/uploads/linked")).unwrap();
        let report = measure();
        assert!(report.partial);
        assert_eq!(report.total().bytes, 37);
    }
}

#[test]
fn reparse_points_are_recognized_even_with_other_attribute_bits() {
    for attributes in [0, 0x10, 0x80, 0x1010] {
        assert!(!reparse_point(attributes));
        assert!(reparse_point(attributes | 0x0400));
    }
}

#[cfg(unix)]
#[test]
fn a_link_to_a_readable_directory_is_rejected_before_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    put(tmp.path(), "files/attachment", 23);
    std::os::unix::fs::symlink("files", tmp.path().join("uploads")).unwrap();
    let root = directory(tmp.path());
    assert!(link(&root.symlink_metadata("uploads").unwrap()));
    assert!(!link(&root.symlink_metadata("files").unwrap()));
    let report = scan(&root, SystemTime::now(), ENTRY_LIMIT);
    assert!(report.partial);
    assert_eq!(report.total(), StorageTally::default());
}
