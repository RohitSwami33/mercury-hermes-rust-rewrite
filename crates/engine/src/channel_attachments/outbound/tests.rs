use super::*;
use tempfile::tempdir;

fn capture(root: &Path, path: &str) -> Option<Vec<u8>> {
    ChannelAttachments::reply_snapshot(root, path).map(|(name, data)| {
        assert_eq!(name, Path::new(path).file_name().unwrap().to_str().unwrap());
        data
    })
}

#[test]
fn text_and_media_require_a_supported_type_and_matching_bytes() {
    let root = tempdir().unwrap();
    for (name, content) in [
        ("report.md", &b"Results"[..]),
        ("table.csv", b"x,y\n1,2"),
        ("sheet.JSON", b"{}"),
        ("picture.png", b"\x89PNG\r\n\x1a\nfixture"),
        ("photo.jpg", b"\xff\xd8\xfftest"),
        ("cat.gif", b"GIF89a..."),
        ("image.webp", b"RIFFxxxxWEBPtest"),
        ("manual.pdf", b"%PDF-1.7\n"),
        ("voice.ogg", b"OggS..."),
        ("voice.wav", b"RIFFxxxxWAVEtest"),
        ("music.mp3", b"ID3..."),
        ("frame.mp3", b"\xff\xfb\x90\x64"),
        ("clip.mp4", b"\0\0\0\x18ftypisom"),
    ] {
        let path = root.path().join(name);
        fs::write(&path, content).unwrap();
        for request in [name, path.to_str().unwrap()] {
            assert_eq!(
                capture(root.path(), request).as_deref(),
                Some(content),
                "{request}"
            );
        }
    }
    for (name, content) in [
        ("empty.txt", &b""[..]),
        ("wrong.png", b"text"),
        ("wrong.pdf", b"bad"),
        ("wrong.txt", b"%PDF-1.4"),
        ("binary.md", b"a\0b"),
        ("invalid.txt", b"\xff"),
        ("script.txt", b"#!/bin/fixture"),
        ("unknown.bin", b"ok"),
        ("result.exe", b"ok"),
        ("no-extension", b"ok"),
        ("apple.key", b"hello"),
        ("image.jpg", b"GIF89a"),
        ("bad.webP", b"RIFF"),
        ("bad.wav", b"RIFFxxxxWEBP"),
        ("wrong-box.mp4", b"\0\0\0\x18moovisom"),
        ("wrong-size.mov", b"XX\0\x18ftypisom"),
        ("partial.wav", b"xxxx0000WAVE"),
        ("layer.mp3", b"\xff\xe0"),
        ("sync.mp3", b"\xff\x06"),
        ("short.mp3", b"\xff"),
        ("prefix.mp3", b"\x00\xfb"),
        ("credentials.json", b"{}"),
        ("log.csv", b"password=fixture-placeholder"),
        ("config.json", br#"{"access_token":"sample-value"}"#),
        ("image.png", b"\x89PNG\r\n\x1a\nsecret=fixture-value"),
    ] {
        fs::write(root.path().join(name), content).unwrap();
        assert_eq!(capture(root.path(), name), None, "{name}");
    }
}

#[test]
fn workspace_boundary_protected_names_and_aliases_are_checked_before_staging() {
    for name in [
        " leading.txt",
        "tab\tname.txt",
        "line\nbreak.txt",
        "file.txt ",
        "trailing.",
    ] {
        assert!(!allowed_name(name), "{name:?}");
    }
    let home = tempdir().unwrap();
    let root = home.path().join("workspace");
    fs::create_dir(&root).unwrap();
    fs::write(home.path().join("outside.txt"), b"outside").unwrap();
    for path in [
        ".env.prod.txt",
        ".git/index.md",
        ".config/gh/hosts.yml",
        ".ssh/notes.txt",
        "id_rsa_backup.txt",
        "node_modules/notes.md",
        "__pycache__/log.txt",
        "venv/log.txt",
        "tokens.json",
        "AUTH.JSON",
        "google_client_secret.json",
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"fixture").unwrap();
        assert!(capture(&root, path).is_none(), "{path}");
    }
    for path in [
        "",
        "../outside.txt",
        "a/../../outside.txt",
        "folder:stream.txt",
        "file.txt.",
        ".",
        "./.git/index.md",
    ] {
        assert!(capture(&root, path).is_none());
    }
    assert!(capture(&root, home.path().join("outside.txt").to_str().unwrap()).is_none());
    fs::hard_link(home.path().join("outside.txt"), root.join("alias.txt")).unwrap();
    assert!(capture(&root, "alias.txt").is_none());
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(home.path().join("outside.txt"), root.join("link.txt")).unwrap();
        symlink(home.path(), root.join("alias")).unwrap();
        symlink(&root, home.path().join("new")).unwrap();
        fs::write(root.join("report.txt"), b"ok").unwrap();
        symlink("report.txt", root.join("indirect.txt")).unwrap();
        for path in ["link.txt", "alias/outside.txt", "indirect.txt"] {
            assert!(capture(&root, path).is_none());
        }
        assert!(capture(&home.path().join("new"), "report.txt").is_none());
        symlink("report.txt", root.join(".gitignore")).unwrap();
        assert!(capture(&root, "report.txt").is_none());
    }
}

#[test]
fn workspace_and_nested_ignore_rules_apply_in_order() {
    let root = tempdir().unwrap();
    let root = root.path();
    fs::create_dir_all(root.join("charts/output")).unwrap();
    fs::create_dir_all(root.join("notes")).unwrap();
    fs::write(
        root.join(".gitignore"),
        "# fixture\n*.csv\n*.md\n/only-here.txt\ncharts/**/hidden?.txt\nnotes/\n[ab].txt\n",
    )
    .unwrap();
    fs::write(
        root.join(".hermesignore"),
        "!public.csv\n!*.md\nprivate.md\n!notes/kept.txt\n",
    )
    .unwrap();
    fs::write(root.join("charts/.gitignore"), "!published.csv\n").unwrap();
    fs::write(root.join("charts/.hermesignore"), "local.md\n").unwrap();
    for (allowed, path) in [
        (true, "public.csv"),
        (true, "charts/published.csv"),
        (true, "charts/only-here.txt"),
        (true, "report.md"),
        (false, "private.csv"),
        (false, "private.md"),
        (false, "charts/local.md"),
        (false, "only-here.txt"),
        (false, "charts/hidden0.txt"),
        (false, "charts/output/hidden1.txt"),
        (false, "charts/a.txt"),
        (false, "notes/kept.txt"),
    ] {
        fs::write(root.join(path), b"fixture").unwrap();
        assert_eq!(capture(root, path).is_some(), allowed, "{path}");
    }
    for bad in [
        b"unclosed[".to_vec(),
        vec![b'x'; 256 * 1024 + 1],
        vec![0xff],
    ] {
        fs::write(root.join(".gitignore"), bad).unwrap();
        assert!(capture(root, "report.md").is_none());
    }
}

#[test]
fn ignore_files_share_one_budget_across_directories() {
    let root = tempdir().unwrap();
    let sub = root.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("report.txt"), b"report").unwrap();
    let half = "#".repeat(128 * 1024);
    fs::write(root.path().join(".gitignore"), &half).unwrap();
    fs::write(sub.join(".gitignore"), &half).unwrap();
    assert!(capture(root.path(), "sub/report.txt").is_some());
    fs::write(sub.join(".gitignore"), format!("{half}\n")).unwrap();
    assert!(capture(root.path(), "sub/report.txt").is_none());
}

#[test]
fn source_size_and_late_policy_changes_fail_closed() {
    let root = tempdir().unwrap();
    let root = root.path();
    let file = root.join("report.txt");
    fs::write(&file, vec![b'a'; MAX_ATTACHMENT_BYTES as usize]).unwrap();
    assert_eq!(
        capture(root, "report.txt").unwrap().len(),
        MAX_ATTACHMENT_BYTES as usize
    );
    fs::write(&file, vec![b'a'; MAX_ATTACHMENT_BYTES as usize + 1]).unwrap();
    assert!(capture(root, "report.txt").is_none());
    fs::write(&file, b"allowed").unwrap();
    assert!(
        snapshot(root, "report.txt", || fs::write(
            root.join(".hermesignore"),
            "*.txt"
        )
        .unwrap())
        .is_err()
    );
}

#[test]
#[cfg(unix)]
fn checked_bytes_are_rejected_if_the_file_or_ancestor_changes() {
    let root = tempdir().unwrap();
    let root = root.path();
    let dir = root.join("art");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("report.txt");
    fs::write(&file, b"before").unwrap();
    let directory = Dir::open_ambient_dir(&dir, ambient_authority()).unwrap();
    let mut source = Source::open(&directory, "report.txt").unwrap();
    assert!(source.unchanged().unwrap());
    fs::write(&file, b"modified").unwrap();
    assert!(!source.unchanged().unwrap());
    assert!(source.read(6).is_err());
    use std::io::Seek;
    assert_eq!(source.file.stream_position().unwrap(), 7);
    assert!(
        snapshot(root, "art/report.txt", || fs::write(&file, b"new content")
            .unwrap())
        .is_err()
    );
    assert!(
        snapshot(root, "art/report.txt", || {
            fs::rename(&file, root.join("original.txt")).unwrap();
            fs::write(&file, b"new content").unwrap();
        })
        .is_err()
    );
    assert!(
        snapshot(root, "art/report.txt", || {
            fs::rename(&dir, root.join("old")).unwrap();
            fs::create_dir(&dir).unwrap();
            fs::rename(root.join("old/report.txt"), &file).unwrap();
        })
        .is_err()
    );
}

#[test]
#[cfg(unix)]
fn ignore_lookup_errors_are_not_treated_as_missing_policy_files() {
    // A file descriptor in place of a directory yields ENOTDIR even when
    // running as root, unlike tests based on read permissions.
    let file = tempfile::tempfile().unwrap();
    let dir = Dir::from_std_file(file);
    let error = ignore::Rules::default().extend(&dir, 0).unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotADirectory
    );
}

#[test]
fn large_ignore_lists_still_distinguish_public_and_private_reports() {
    let root = tempdir().unwrap();
    let rules: String = (0..640)
        .map(|i| format!("/reports/{i:04}/private-*.txt\n"))
        .collect();
    fs::write(root.path().join(".gitignore"), rules).unwrap();
    let dir = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
    let mut rules = ignore::Rules::default();
    rules.extend(&dir, 0).unwrap();
    assert!(rules.ignored(&["reports", "0639", "private-march.txt"], false));
    assert!(!rules.ignored(&["reports", "0639", "public-march.txt"], false));
}

#[test]
fn child_globs_cannot_reopen_or_exclude_the_parent_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
    for wildcard in ["*", "**"] {
        let pattern = format!(
            "reports/\n!reports/{wildcard}\nshared/{wildcard}\n!shared/summary.csv\narchive\n!archive/\n"
        );
        fs::write(root.path().join(".gitignore"), pattern).unwrap();
        let mut rules = ignore::Rules::default();
        rules.extend(&dir, 0).unwrap();
        assert!(rules.ignored(&["reports"], true));
        assert!(!rules.ignored(&["reports"], false));
        assert!(!rules.ignored(&["shared"], true));
        assert!(!rules.ignored(&["shared", "summary.csv"], false));
        assert!(rules.ignored(&["shared", "other.csv"], false));
        assert!(!rules.ignored(&["archive"], true));
        assert!(rules.ignored(&["archive"], false));
    }
}
