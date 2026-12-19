use super::*;

fn list(home: &Path, target: &str) -> Result<Value> {
    manage(home, false, &json!({"action":"list","target":target}))
}

fn add(home: &Path, target: &str, text: &str) -> Result<Value> {
    let before = list(home, target)?;
    manage(
        home,
        false,
        &json!({"action":"add","target":target,"content":text,"expected_revision":before["revision"]}),
    )
}

fn change(page: &Value, index: usize, text: Option<&str>) -> Value {
    let mut request = json!({"action":"delete","target":page["target"],
        "expected_revision":page["revision"],"id":page["entries"][index]["id"]});
    if let Some(text) = text {
        request["action"] = json!("edit");
        request["content"] = json!(text);
    }
    request
}

#[test]
fn exact_entries_change_without_an_optional_view_or_an_agent_turn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    assert_eq!(add(home, "memory", "blue")?["entry_count"], 1);
    assert_eq!(add(home, "memory", "blue skies")?["entry_count"], 2);
    add(home, "user", "blue")?;
    let before = list(home, "memory")?;
    assert!(before["modified_ms"].is_u64());
    assert_eq!(before["revision"].as_str().unwrap().len(), 64);
    assert_eq!(before["entries"][0]["text"], "blue");
    assert_ne!(before["entries"][0]["id"], before["entries"][1]["id"]);
    let edit = change(&before, 0, Some("violet"));
    assert_eq!(manage(home, false, &edit)?["success"], true);
    assert!(manage(home, false, &edit).is_err());
    let edited = list(home, "memory")?;
    assert_ne!(before["revision"], edited["revision"]);
    assert_eq!(edited["entries"][0]["text"], "violet");
    assert_eq!(edited["entries"][1]["text"], "blue skies");
    let deleted = manage(home, false, &change(&edited, 0, None))?;
    assert_eq!(
        deleted,
        json!({"success":true,"target":"memory","entry_count":1})
    );
    let opened = MemoryStore::open(&home.join("memories"))?;
    assert_eq!(opened.entries("memory")?, ["blue skies"]);
    assert_eq!(opened.entries("user")?, ["blue"]);
    Ok(())
}

#[test]
fn unreadable_note_paths_are_not_empty_pages() -> Result<()> {
    let profile = tempfile::tempdir()?;
    // An embedded NUL fails even when the test runner can bypass file permissions.
    let invalid = profile.path().join("memories\0");
    let error = Page::read(&invalid, Target::Memory, "", 0)
        .err()
        .expect("invalid storage paths must fail");
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidInput
    );
    Ok(())
}

#[test]
fn ambiguous_rows_cannot_change_the_first_matching_note() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let home = profile.path();
    let dir = home.join("memories");
    assert!(Page::read(&dir, Target::Memory, "", 0)?.entries.is_empty());
    fs::create_dir(&dir)?;
    assert!(Page::read(&dir, Target::Memory, "", 0)?.entries.is_empty());
    let file = dir.join("MEMORY.md");
    let contents = ["alpha", "keep between", "alpha"].join(ENTRY_DELIMITER);
    fs::write(&file, &contents)?;
    let page = list(home, "memory")?;
    assert_eq!(page["entries"][2]["text"], "alpha");
    assert_ne!(page["entries"][0]["id"], page["entries"][2]["id"]);
    assert!(add(home, "memory", "new note").is_err());
    assert!(manage(home, false, &change(&page, 1, None)).is_err());
    assert_eq!(fs::read_to_string(&file)?, contents);
    for replacement in [Some("replaced"), None] {
        let result = manage(home, false, &change(&page, 2, replacement));
        assert!(result.unwrap_err().to_string().contains("Duplicate note"));
        assert_eq!(fs::read_to_string(&file)?, contents);
    }
    assert!(Page::read(&file, Target::Memory, "", 0).is_err());
    Ok(())
}

#[test]
fn replays_cross_target_forgeries_and_competing_edits_fail_closed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let home = dir.path();
    for profile in [home, other.path()] {
        for target in ["memory", "user"] {
            add(profile, target, "same")?;
        }
    }
    let page = list(home, "memory")?;
    let delete = change(&page, 0, None);
    assert!(manage(other.path(), false, &delete).is_err());
    let mut wrong = delete.clone();
    wrong["target"] = json!("user");
    assert!(manage(home, false, &wrong).is_err());
    for (key, value) in [
        ("id", json!("0.forged")),
        ("expected_revision", json!("old")),
        ("profile", json!("other")),
        ("target", json!("../../other")),
    ] {
        let mut forged = delete.clone();
        forged[key] = value;
        assert!(manage(home, false, &forged).is_err(), "{key}");
    }
    let root = home.to_owned();
    let a = std::thread::spawn(move || manage(&root, false, &delete).is_ok());
    let edit = manage(home, false, &change(&page, 0, Some("new"))).is_ok();
    assert_ne!(edit, a.join().unwrap());
    assert_eq!(list(other.path(), "memory")?["entries"][0]["text"], "same");
    assert_eq!(list(home, "user")?["entries"][0]["text"], "same");
    Ok(())
}

#[test]
fn disabled_providers_do_not_reveal_create_or_reuse_note_revisions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let request = json!({"target":"memory","action":"list"});
    assert_eq!(manage(home, true, &request)?["active"], false);
    assert!(!home.join("memories").exists());
    add(home, "memory", "evergreen")?;
    let before = list(home, "memory")?;
    let change = change(&before, 0, None);
    let set = |change: Value| ProfileSettings::update(home, change.as_object().unwrap());
    for provider in ["off", "external", "reliquary"] {
        set(json!({"memory_provider":provider}))?;
        assert_eq!(
            list(home, "memory")?,
            json!({"target":"memory","active":false,"entries":[]})
        );
        assert!(manage(home, false, &change).is_err());
    }
    set(json!({"memory_provider":"auto"}))?;
    assert!(manage(home, false, &change).is_err());
    assert_eq!(list(home, "memory")?["entries"][0]["text"], "evergreen");
    set(json!({"memory_provider":"notes","memory_enabled":false}))?;
    assert_eq!(list(home, "user")?["active"], true);
    assert_eq!(list(home, "memory")?["active"], false);
    set(json!({"memory_enabled":true,"user_profile_enabled":false}))?;
    assert_eq!(list(home, "user")?["active"], false);
    assert_eq!(list(home, "memory")?["active"], true);
    Ok(())
}

#[test]
fn pages_count_rows_and_never_replace_hidden_or_clipped_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let notes = home.join("memories");
    fs::create_dir(&notes)?;
    let path = notes.join("USER.md");
    let text = [
        "蓝色".to_owned(),
        "黄".repeat(1024),
        "绿".repeat(1025),
        "Bearer example12345".to_owned(),
    ]
    .join(ENTRY_DELIMITER);
    fs::write(&path, &text)?;
    let page = |offset: usize, limit: usize| {
        manage(
            home,
            false,
            &json!({"target":"user","action":"list","offset":offset,"limit":limit}),
        )
    };
    let first = page(0, 1)?;
    assert_eq!(first["next_offset"], 1);
    assert_eq!(first["total"], 4);
    assert_eq!(first["entries"][0]["text"], "蓝色");
    assert_eq!(first["entries"].as_array().unwrap().len(), 1);
    let second = page(1, 2)?;
    assert_eq!(second["revision"], first["revision"]);
    assert_eq!(second["next_offset"], 3);
    assert_eq!(second["entries"][0]["editable"], true);
    assert_eq!(second["entries"][1]["editable"], false);
    assert_eq!(
        second["entries"][1]["text"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        1024
    );
    let last = page(3, 100)?;
    assert!(last["next_offset"].is_null());
    assert_eq!(last["entries"][0]["editable"], false);
    assert!(!last.to_string().contains("example12345"));
    for edit in [
        change(&last, 0, Some("replacement")),
        change(&second, 1, Some("replacement")),
    ] {
        assert!(manage(home, false, &edit).is_err());
    }
    assert!(page(4, 100)?["entries"].as_array().unwrap().is_empty());
    assert!(page(5, 1).is_err());
    assert!(page(0, 0).is_err());
    assert!(page(0, 101).is_err());
    assert_eq!(fs::read_to_string(&path)?, text);
    Ok(())
}

#[test]
fn review_reuses_native_limits_and_one_entry_validation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    ProfileSettings::update(home, json!({"memory_char_limit":32}).as_object().unwrap())?;
    add(home, "memory", "a")?;
    add(home, "memory", "b")?;
    let page = list(home, "memory")?;
    for invalid in [
        "",
        "  ",
        "a",
        "b",
        "\r",
        "bad\0text",
        "bad\n§\nentry",
        "§\nentry",
        "A string that exceeds the configured memory limit",
    ] {
        assert!(
            manage(home, false, &change(&page, 0, Some(invalid))).is_err(),
            "{invalid:?}"
        );
    }
    assert!(
        manage(
            home,
            false,
            &json!({"target":"memory","action":"add","expected_revision":"old","content":"more"})
        )
        .is_err()
    );
    assert!(
        manage(
            home,
            false,
            &json!({"target":"memory","action":"delete","id":"forged"})
        )
        .is_err()
    );
    assert_eq!(list(home, "memory")?, page);
    Ok(())
}

#[test]
fn an_exactly_full_entry_can_shrink_but_oversized_text_needs_manual_review() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    ProfileSettings::update(root, json!({"memory_char_limit":32}).as_object().unwrap())?;
    add(root, "memory", &"蓝".repeat(32))?;
    let edit = |new| -> Result<Value> {
        manage(root, false, &change(&list(root, "memory")?, 0, Some(new)))
    };
    assert_eq!(edit("short")?["success"], true);
    let file = root.join("memories/MEMORY.md");
    let oversized = "绿".repeat(33);
    fs::write(&file, &oversized)?;
    assert!(edit("smaller").is_err());
    assert_eq!(fs::read_to_string(&file)?, oversized);
    assert!(Page::read(&file, Target::Memory, "", 0).is_err());
    let remove = change(&list(root, "memory")?, 0, None);
    assert_eq!(manage(root, false, &remove)?["entry_count"], 0);
    assert_eq!(fs::read(&file)?, b"");
    Ok(())
}
