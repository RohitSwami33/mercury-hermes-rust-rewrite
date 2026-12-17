use super::*;
use std::fs;

fn edit(path: &str, from: &str, to: &str) -> Value {
    json!({"path":path,"hunks":[{"line":1,"remove":[from],"insert":[to]}]})
}

fn pair() -> Value {
    json!({"files":[edit("first", "one", "1"),edit("second", "two", "2")]})
}

fn observed_pair() -> (TempDir, Context) {
    let (root, context) = workspace();
    for (path, text) in [("first", "one\n"), ("second", "two\r\n")] {
        fs::write(root.path().join(path), text).unwrap();
        read(&context, path);
    }
    (root, context)
}

fn render(source: &str, hunks: Value) -> Result<String> {
    let request: patch::Request = decode(&json!({"files":[{"path":"a","hunks":hunks}]}))?;
    request.validate()?;
    request.files[0].apply(source)
}

#[test]
fn adjacent_replacements_use_original_coordinates_and_verbatim_context() -> Result<()> {
    let before = "头 \t\r\nA\nB\r\n \n末尾  \r\n";
    let hunks = json!([
        {"line":2,"before":["头"],"remove":["A"],"insert":["α","β"],"after":["B "]},
        {"line":3,"before":["A\t"],"remove":["B"],"insert":["γ"],"after":["","末尾"]}
    ]);
    assert_eq!(
        render(before, hunks)?.as_bytes(),
        "头 \t\r\nα\nβ\nγ\r\n \n末尾  \r\n".as_bytes()
    );
    assert_eq!(
        render(
            "a\r\nb\nc\r\nd",
            json!([
                {"line":1,"remove":["a","b","c"],"insert":["A","B","C","D"]}
            ])
        )?,
        "A\r\nB\nC\r\nD\r\nd"
    );
    Ok(())
}

#[test]
fn deleting_a_suffix_never_rewrites_the_last_surviving_line() -> Result<()> {
    let deletion = json!([{"line":3,"remove":["old","tail"],"insert":[]}]);
    for suffix in ["old\r\ntail", "old\ntail\r\n"] {
        let before = format!("α\nβ  \r\n{suffix}");
        assert_eq!(
            render(&before, deletion.clone())?.as_bytes(),
            "α\nβ  \r\n".as_bytes()
        );
    }
    assert_eq!(
        render("a", json!([{"line":1,"remove":["a"],"insert":[]}]))?,
        ""
    );
    Ok(())
}

#[test]
fn unterminated_eof_stays_unterminated_when_the_replacement_grows_or_shrinks() -> Result<()> {
    assert_eq!(
        render("a", json!([{"line":1,"remove":["a"],"insert":["b","c"]}]))?,
        "b\nc"
    );
    assert_eq!(
        render(
            "a\r\nb",
            json!([{"line":2,"remove":["b"],"insert":["x","y"]}])
        )?,
        "a\r\nx\r\ny"
    );
    assert_eq!(
        render(
            "a\r\nb",
            json!([{"line":1,"remove":["a","b"],"insert":["x"]}])
        )?,
        "x"
    );
    assert_eq!(
        render("a\nb\n", json!([{"line":2,"remove":["b"],"insert":["x"]}]))?,
        "a\nx\n"
    );
    Ok(())
}

#[test]
fn a_context_match_cannot_relax_edited_rows_or_match_another_location() {
    for hunks in [
        json!([{"line":0,"remove":["a"],"insert":["z"]}]),
        json!([{"line":usize::MAX,"remove":["a"],"insert":["z"]}]),
        json!([{"line":4,"remove":["a"],"insert":["z"]}]),
        json!([{"line":1,"remove":["a"],"insert":["a"]}]),
        json!([{"line":2,"remove":["b"],"insert":["z"]}]),
        json!([{"line":2,"remove":["b "],"insert":["z"],"before":["x"]}]),
        json!([{"line":2,"remove":["b "],"insert":["z"],"after":["x"]}]),
        json!([{"line":2,"remove":["b "],"insert":["z"],"before":[" a"]}]),
        json!([{"line":1,"remove":["a"],"insert":[],"before":["x"]}]),
        json!([{"line":3,"remove":["c"],"insert":[],"after":["x"]}]),
        json!([{"line":2,"remove":["a"],"insert":[]}]),
        json!([{"line":1,"remove":["a","b "],"insert":[]},{"line":2,"remove":["b "],"insert":[]}]),
        json!([{"line":3,"remove":["c"],"insert":[]},{"line":1,"remove":["a"],"insert":[]}]),
    ] {
        assert!(render("a\r\nb \nc\n", hunks.clone()).is_err(), "{hunks}");
    }
}

#[test]
fn both_changes_require_one_approval_and_can_be_restored_by_their_receipts() -> Result<()> {
    let (root, context) = observed_pair();
    let profile = tempfile::tempdir()?;
    let context = context.with_checkpoints(profile.path(), true, 4)?;
    let request = validate("patch", &pair(), &context)?;
    assert!(request.mutates_workspace);
    assert!(request.summary.contains("first") && request.summary.contains("second"));
    assert!(invoke("patch", &pair(), &context).is_err());
    let result = invoke("patch", &pair(), &context.with_write_approval(true))?;
    assert_eq!(result["verified"], true);
    assert_eq!(result["files"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read(root.path().join("first"))?, b"1\n");
    assert_eq!(fs::read(root.path().join("second"))?, b"2\r\n");
    let store = crate::checkpoint::Store::open(profile.path(), 4)?;
    for (i, name) in ["first", "second"].iter().enumerate() {
        let file = &result["files"][i];
        assert_eq!(file["path"], *name);
        assert_eq!(file["created"], false);
        assert_eq!(file["checkpoint_ready"], true);
        let plan = store.prepare_restore(file["checkpoint_id"].as_str().unwrap())?;
        store.restore(&plan, true)?;
    }
    assert_eq!(fs::read(root.path().join("first"))?, b"one\n");
    assert_eq!(fs::read(root.path().join("second"))?, b"two\r\n");
    Ok(())
}

#[test]
fn a_stale_or_malformed_second_edit_leaves_the_first_untouched() -> Result<()> {
    let (root, context) = observed_pair();
    let profile = tempfile::tempdir()?;
    let approved = context
        .with_checkpoints(profile.path(), true, 2)?
        .with_write_approval(true);
    let mut bad = pair();
    bad["files"][1]["hunks"][0]["remove"][0] = json!("different");
    assert!(invoke("patch", &bad, &approved).is_err());
    validate("patch", &pair(), &context)?;
    fs::write(root.path().join("second"), "editor\n")?;
    assert!(invoke("patch", &pair(), &approved).is_err());
    assert_eq!(fs::read(root.path().join("first"))?, b"one\n");
    assert_eq!(fs::read(root.path().join("second"))?, b"editor\n");
    fs::remove_file(root.path().join("second"))?;
    assert!(invoke("patch", &pair(), &approved).is_err());
    assert!(!root.path().join("second").exists());
    assert!(
        crate::checkpoint::Store::open(profile.path(), 2)?
            .list()?
            .is_empty()
    );
    Ok(())
}

#[test]
fn a_late_edit_survives_even_when_the_session_rereads_it_after_planning() -> Result<()> {
    let (root, context) = observed_pair();
    let profile = tempfile::tempdir()?;
    let approved = context
        .with_checkpoints(profile.path(), true, 2)?
        .with_write_approval(true);
    #[cfg(windows)]
    let approved = approved.scoped_dir()?;
    let plan = prepare_patch(&approved, patch_targets(&approved, &pair())?)?;
    fs::write(root.path().join("second"), "user change")?;
    read(&approved, "second");
    let response = apply_patch(&approved, plan)?;
    assert_eq!(response["verified"], false);
    assert_eq!(response["failed_path"], "second");
    assert!(response["error"].as_str().unwrap().contains("changed"));
    assert_eq!(response["files"].as_array().unwrap().len(), 1);
    assert_eq!(response["files"][0]["checkpoint_ready"], true);
    assert_eq!(fs::read(root.path().join("first"))?, b"1\n");
    assert_eq!(fs::read(root.path().join("second"))?, b"user change");
    let store = crate::checkpoint::Store::open(profile.path(), 2)?;
    assert_eq!(store.list()?.len(), 1);
    Ok(())
}

#[test]
fn checkpoint_capacity_is_reserved_for_the_whole_batch_before_saving() -> Result<()> {
    let (root, context) = observed_pair();
    let profile = tempfile::tempdir()?;
    let approved = context
        .with_checkpoints(profile.path(), true, 1)?
        .with_write_approval(true);
    assert!(invoke("patch", &pair(), &approved).is_err());
    assert!(
        crate::checkpoint::Store::open(profile.path(), 1)?
            .list()?
            .is_empty()
    );
    assert_eq!(fs::read(root.path().join("first"))?, b"one\n");
    assert_eq!(fs::read(root.path().join("second"))?, b"two\r\n");
    let result = invoke("patch", &pair(), &context.with_write_approval(true))?;
    assert_eq!(result["verified"], true);
    assert!(result["files"][0].get("checkpoint_id").is_none());
    Ok(())
}

#[test]
fn a_patch_cannot_escape_the_workspace_or_use_a_second_alias() -> Result<()> {
    let (root, context) = observed_pair();
    let outside = tempfile::tempdir()?;
    let file = outside.path().join("file");
    fs::write(&file, "one")?;
    fs::hard_link(root.path().join("first"), root.path().join("alias"))?;
    fs::create_dir(root.path().join(".git"))?;
    fs::write(root.path().join(".git/config"), "one")?;
    for name in [
        "first",
        "./first",
        "alias",
        ".git/config",
        "../file",
        file.to_str().unwrap(),
    ] {
        let input = json!({"files":[edit("first","one","1"),edit(name,"one","2")]});
        assert!(validate("patch", &input, &context).is_err(), "{name}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&file, root.path().join("link"))?;
        assert!(
            validate(
                "patch",
                &json!({"files":[edit("link","one","x")]}),
                &context
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn redaction_allows_an_approved_patch_to_ordinary_files() -> Result<()> {
    let (root, mut context) = workspace();
    context.redact_secrets = true;
    let path = root.path().join("first");
    fs::write(&path, "one\nkeep this line\n")?;
    read(&context, "first");
    let args = json!({"files":[edit("first", "one", "replacement")]});
    let result = invoke("patch", &args, &context.with_write_approval(true))?;
    assert_eq!(result["verified"], true);
    assert_eq!(fs::read(path)?, b"replacement\nkeep this line\n");
    Ok(())
}

#[test]
fn unread_partial_and_masked_inputs_are_not_overwritten() -> Result<()> {
    let (root, context) = workspace();
    let file = root.path().join("first");
    let mut approved = context.with_write_approval(true);
    let args = json!({"files":[edit("first","one","replacement")]});
    fs::write(&file, "one\nBearer example12345\n")?;
    assert!(invoke("patch", &args, &approved).is_err());
    invoke("read_file", &json!({"path":"first","limit":1}), &approved)?;
    assert!(invoke("patch", &args, &approved).is_err());
    read(&approved, "first");
    approved.redact_secrets = true;
    let error = invoke("patch", &args, &approved).unwrap_err();
    assert!(error.to_string().contains("masked credentials"));
    assert_eq!(fs::read(&file)?, b"one\nBearer example12345\n");
    Ok(())
}

#[test]
fn schema_limits_are_enforced_even_for_untrusted_callers() -> Result<()> {
    let (_root, context) = observed_pair();
    let schema = tool_spec("patch").unwrap();
    assert_eq!(schema["parameters"]["required"], json!(["files"]));
    let files = &schema["parameters"]["properties"]["files"];
    assert_eq!(files["maxItems"], 8);
    assert_eq!(files["items"]["additionalProperties"], false);
    assert_eq!(
        files["items"]["properties"]["hunks"]["items"]["additionalProperties"],
        false
    );
    let mut invalid = vec![
        json!({"files":[]}),
        json!({"files":vec![edit("first","one","1");9]}),
        json!({"files":[{"path":"first","hunks":[]}]}),
        json!({"files":[{"path":"first","hunks":vec![json!({"line":1,"remove":["one"],"insert":[]});65]}]}),
        json!({"files":[{"path":"first","hunks":[{"line":1,"remove":[],"insert":["a"]}]}]}),
        json!({"files":[edit("first","one",&"a".repeat(MAX_WRITE_BYTES))]}),
    ];
    for row in ["bad\n", "bad\r", "bad\0"] {
        invalid.push(json!({"files":[edit("first","one",row)]}));
    }
    let mut extra = pair();
    extra["files"][0]["hunks"][0]["unexpected"] = json!(true);
    invalid.push(extra);
    for input in invalid {
        assert!(validate("patch", &input, &context).is_err());
    }
    Ok(())
}

#[test]
fn output_limit_counts_bytes_including_unchanged_lines() -> Result<()> {
    let (root, context) = workspace();
    let file = root.path().join("a");
    let approved = context.with_write_approval(true);
    let padding = "y\n".repeat(100);
    let target = format!("a\n{padding}");
    fs::write(&file, &target)?;
    read(&context, "a");
    let args = |bytes| json!({"files":[edit("a","a",&"x".repeat(bytes))]});
    let room = MAX_WRITE_BYTES - padding.len() - 1;
    assert!(invoke("patch", &args(room + 1), &approved).is_err());
    assert_eq!(fs::read_to_string(&file)?, target);
    assert_eq!(
        invoke("patch", &args(room), &approved)?["files"][0]["bytes_written"],
        MAX_WRITE_BYTES
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_separate_local_type_check_shows_the_edited_module_and_clears_after_restore() -> Result<()>
{
    use crate::processes::{Registry, Request};
    let (root, context) = workspace();
    let profile = tempfile::tempdir()?;
    let approved = context
        .with_checkpoints(profile.path(), true, 4)?
        .with_write_approval(true);
    let a = "mod value; pub const NUMBER: u32 = value::N;";
    let b = "pub const N: u32 = 1;";
    for (path, body) in [("lib.rs", a), ("value.rs", b)] {
        fs::write(root.path().join(path), body)?;
        read(&approved, path);
    }
    let args = json!({"files":[
        edit("lib.rs",a,"mod value; pub const NUMBER: bool = value::N;"),
        edit("value.rs",b,"pub const N: u32 = 2;")
    ]});
    let result = invoke("patch", &args, &approved)?;
    assert_eq!(result["verified"], true);
    let mut registry = Registry::new(root.path(), profile.path());
    let check = || {
        Request::parse(
            "terminal",
            json!({
                "command":"rustc --crate-type lib --error-format=short --emit=metadata -o check.rmeta lib.rs"
            }),
        )
    };
    let report = registry.invoke(check()?, 1, "check-1", None).await?;
    assert_eq!(report["exit_code"], 1, "{report}");
    let stderr = report["stderr"].as_str().unwrap();
    assert!(
        stderr.contains("lib.rs:1:") && stderr.contains("E0308"),
        "{report}"
    );
    let store = crate::checkpoint::Store::open(profile.path(), 4)?;
    for receipt in result["files"].as_array().unwrap() {
        let restore = store.prepare_restore(receipt["checkpoint_id"].as_str().unwrap())?;
        store.restore(&restore, true)?;
    }
    let clean = registry.invoke(check()?, 2, "check-2", None).await?;
    assert_eq!(clean["exit_code"], 0, "{clean}");
    assert!(root.path().join("check.rmeta").is_file());
    Ok(())
}

#[test]
fn a_patch_at_the_exact_argument_budget_is_accepted() -> Result<()> {
    let (_root, context) = observed_pair();
    let mut input = json!({"files":[edit("first","one","")]});
    let remaining = MAX_WRITE_BYTES - serde_json::to_vec(&input)?.len();
    input["files"][0]["hunks"][0]["insert"][0] = json!("x".repeat(remaining));
    assert_eq!(serde_json::to_vec(&input)?.len(), MAX_WRITE_BYTES);
    assert!(validate("patch", &input, &context)?.mutates_workspace);
    Ok(())
}

#[test]
fn a_removed_parent_is_not_recreated_while_applying_a_prepared_patch() -> Result<()> {
    let (root, context) = workspace();
    let parent = root.path().join("nested");
    fs::create_dir(&parent)?;
    fs::write(parent.join("file"), "original")?;
    read(&context, "nested/file");
    let approved = context.with_write_approval(true);
    #[cfg(windows)]
    let approved = approved.scoped_dir()?;
    let args = json!({"files":[edit("nested/file","original","new")]});
    let plan = prepare_patch(&approved, patch_targets(&approved, &args)?)?;
    fs::remove_file(parent.join("file"))?;
    fs::remove_dir(&parent)?;
    let result = apply_patch(&approved, plan)?;
    assert_eq!(result["verified"], false);
    assert_eq!(result["files"], json!([]));
    assert!(!parent.exists());
    Ok(())
}

#[test]
fn patch_uses_workspace_policy_independently_of_terminal_and_external_tools() {
    let mut settings = crate::settings::ProfileSettings::default();
    settings.mcp_tools = false;
    assert!(settings.tool_enabled("patch"));
    assert!(settings.tool_enabled("terminal"));
    assert!(settings.needs_approval("patch", true, false));
    settings.file_tools = false;
    settings.mcp_tools = true;
    for name in ["patch", "write_file", "read_file"] {
        assert!(!settings.tool_enabled(name));
    }
    assert!(settings.tool_enabled("terminal"));
    settings.terminal_tools = false;
    assert!(!settings.tool_enabled("terminal"));
}
