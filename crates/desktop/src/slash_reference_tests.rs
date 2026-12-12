use super::*;
use std::{path::{Path, PathBuf}, sync::Arc};

fn local_composer() -> (Mercury, PathBuf) {
    let (mut app, _boot) = Mercury::new();
    let session = app
        .library
        .as_ref()
        .unwrap()
        .create_session(None, None)
        .unwrap();
    let workspace = session.directory.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    app.current = Some(session);
    (app, workspace)
}

async fn expand(app: &Mercury, prompt: &str, workspace: &Path) -> String {
    let profile = app.library.as_ref().unwrap().root();
    mercury_engine::references::expand(prompt, workspace, profile).await
}

fn pick(app: &mut Mercury, typed: &str, expected: &str) {
    app.composer = text_editor::Content::with_text(typed);
    let index = items(app)
        .iter()
        .position(|item| item.name == expected)
        .unwrap_or_else(|| {
            panic!("{expected} missing from {:?}", items(app));
        });
    let _ = app.update(Message::Slash(Action::Pick(index)));
}

#[tokio::test]
async fn picked_files_with_spaces_and_quotes_expand_the_selected_contents() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (mut app, workspace) = local_composer();
    std::fs::write(workspace.join("design"), "the wrong sibling").unwrap();
    let names = vec![
        "design notes.md",
        "writer's notes.md",
        "notes [final].md",
        "`draft` notes.md",
    ];
    // Windows reserves double quotes, colons, and trailing periods in filenames.
    #[cfg(not(windows))]
    let names = names
        .into_iter()
        .chain([
            "design \"final\" notes.md",
            "writer's \"final\" notes.md",
            "design:2",
            "design notes:",
            "design.",
        ])
        .collect::<Vec<_>>();
    for (number, name) in names.into_iter().enumerate() {
        let sentinel = format!("selected file {number}");
        std::fs::write(workspace.join(name), &sentinel).unwrap();
        pick(&mut app, "Summarize @file:", &format!("@file:{name}"));
        let prompt = app.composer.text();
        let expanded = expand(&app, &prompt, &workspace).await;
        assert!(expanded.contains(&sentinel), "{prompt}\n{expanded}");
        assert!(!expanded.contains("the wrong sibling"), "{expanded}");
        assert!(!expanded.contains("Context Warnings"), "{expanded}");
        assert!(prompt.trim_end_matches('\n').ends_with(' '));
    }
}

#[tokio::test]
async fn quoted_folder_completions_stay_browsable_and_expand_the_selected_listing() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (mut app, workspace) = local_composer();
    let directory = "review team's docs";
    std::fs::create_dir(workspace.join(directory)).unwrap();
    std::fs::create_dir(workspace.join(directory).join("nested notes")).unwrap();
    std::fs::write(
        workspace.join(directory).join("plan notes.md"),
        "selected nested file",
    )
    .unwrap();
    std::fs::write(
        workspace
            .join(directory)
            .join("nested notes")
            .join("agenda.md"),
        "agenda",
    )
    .unwrap();
    pick(
        &mut app,
        "List @folder:review",
        &format!("@folder:{directory}/"),
    );
    let expanded = expand(&app, &app.composer.text(), &workspace).await;
    assert!(expanded.contains("- plan notes.md"), "{expanded}");
    assert!(!expanded.contains("Context Warnings"), "{expanded}");
    let nested = format!("@folder:{directory}/nested notes/");
    let index = items(&app)
        .iter()
        .position(|item| item.name == nested)
        .expect("a quoted folder offers its children");
    let _ = app.update(Message::Slash(Action::Pick(index)));
    let expanded = expand(&app, &app.composer.text(), &workspace).await;
    assert!(expanded.contains("- agenda.md"), "{expanded}");
    assert!(!expanded.contains("Context Warnings"), "{expanded}");

    pick(
        &mut app,
        "Read @file:review",
        &format!("@file:{directory}/"),
    );
    // Continuing to type after choosing a folder stays inside its closing quote.
    let _ = app.update(Message::Edit(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("pl".into())),
    )));
    let file = format!("@file:{directory}/plan notes.md");
    let index = items(&app)
        .iter()
        .position(|item| item.name == file)
        .expect("typing filters within the quoted folder");
    let _ = app.update(Message::Slash(Action::Pick(index)));
    let expanded = expand(&app, &app.composer.text(), &workspace).await;
    assert!(expanded.contains("selected nested file"), "{expanded}");
    assert!(!expanded.contains("Context Warnings"), "{expanded}");
}

#[test]
fn unsupported_quote_combinations_leave_the_draft_intact() {
    crate::interaction_tests::isolated_ui_test(|| {
        let path = "writer's \"final\" `notes`.md";
        assert!(reference_path_value(path).is_none());
        #[cfg(not(windows))]
        {
            let (mut app, workspace) = local_composer();
            std::fs::write(workspace.join(path), "content").unwrap();
            app.composer = text_editor::Content::with_text("Read @file:writer");
            let before = app.composer.text();
            let choices = items(&app);
            let index = choices
                .iter()
                .position(|item| item.name == format!("@file:{path}"))
                .unwrap();
            assert_eq!(choices[index].description, UNSUPPORTED_REFERENCE_NAME);
            let _ = app.update(Message::Slash(Action::Pick(index)));
            assert_eq!(app.composer.text(), before);
            assert!(app.banner.as_ref().is_some_and(|banner| banner.error && banner.text == UNSUPPORTED_REFERENCE_NAME));
        }
    });
}

#[tokio::test]
async fn an_earlier_mention_keeps_quoted_file_and_folder_completions_available() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (mut app, workspace) = local_composer();
    std::fs::write(
        workspace.join("design @team notes.md"),
        "selected team notes",
    )
    .unwrap();
    std::fs::create_dir(workspace.join("review @team docs")).unwrap();
    std::fs::write(
        workspace.join("review @team docs").join("outline.md"),
        "outline",
    )
    .unwrap();
    for (typed, expected, content) in [
        (
            "ask @alex about @file:\"design @t",
            "@file:design @team notes.md",
            "selected team notes",
        ),
        (
            "ask @alex about @folder:'review @t",
            "@folder:review @team docs/",
            "- outline.md",
        ),
    ] {
        pick(&mut app, typed, expected);
        let prompt = app.composer.text();
        assert!(prompt.starts_with("ask @alex about "), "{prompt}");
        let expanded = expand(&app, &prompt, &workspace).await;
        assert!(expanded.contains(content), "{prompt}\n{expanded}");
        assert!(!expanded.contains("Context Warnings"), "{expanded}");
    }
}

#[tokio::test]
async fn manually_typed_legacy_references_keep_their_paths_and_line_ranges() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (app, workspace) = local_composer();
    std::fs::write(workspace.join("plain.md"), "first\nsecond\nthird\n").unwrap();
    std::fs::write(workspace.join("my notes.md"), "quoted legacy contents").unwrap();
    std::fs::create_dir(workspace.join("notes folder")).unwrap();
    std::fs::write(workspace.join("notes folder").join("outline.md"), "outline").unwrap();
    for prompt in [
        "@file:plain.md:2-2",
        "@file:\"plain.md\":2",
        "@file:'plain.md':2-2",
        "@file:`plain.md`:2",
    ] {
        let expanded = expand(&app, prompt, &workspace).await;
        assert!(expanded.contains("    2 second"), "{expanded}");
        assert!(
            !expanded.contains("first") && !expanded.contains("third"),
            "{expanded}"
        );
        assert!(!expanded.contains("Context Warnings"), "{expanded}");
    }
    for quote in ['"', '\'', '`'] {
        let expanded = expand(
            &app,
            &format!("@file:{quote}my notes.md{quote} @folder:{quote}notes folder{quote}"),
            &workspace,
        )
        .await;
        assert!(expanded.contains("quoted legacy contents"), "{expanded}");
        assert!(expanded.contains("- outline.md"), "{expanded}");
        assert!(!expanded.contains("Context Warnings"), "{expanded}");
    }
}

#[test]
fn only_a_word_starting_with_at_is_a_reference() {
    assert_eq!(reference_token("see notes"), None);
    assert_eq!(reference_token("email a@b"), None);
    assert_eq!(reference_token("read @file:a.md"), Some("@file:a.md"));
}

#[test]
fn only_a_numeric_line_range_needs_quotes() {
    assert_eq!(reference_path_value("dir:name"), Some(("dir:name".into(), false)));
    assert_eq!(reference_path_value("file:12-"), Some(("file:12-".into(), false)));
    assert_eq!(reference_path_value("file:12-34"), Some(("\"file:12-34\"".into(), true)));
}

#[test]
fn completed_references_leave_the_cursor_after_them() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, workspace) = local_composer();
        std::fs::create_dir(workspace.join("docs")).unwrap();
        std::fs::write(workspace.join("design notes.md"), "notes").unwrap();
        for (expected, ending) in [("@folder:docs/", "@folder:docs/X"), ("@file:design notes.md", "@file:\"design notes.md\" X")] {
            pick(&mut app, &format!("Read {}:", expected.split_once(':').unwrap().0), expected);
            app.composer.perform(text_editor::Action::Edit(text_editor::Edit::Insert('X')));
            assert_eq!(app.composer.text().trim_end_matches('\n'), format!("Read {ending}"));
        }
    });
}
