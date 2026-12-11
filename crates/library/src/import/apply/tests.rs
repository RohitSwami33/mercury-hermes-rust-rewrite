use super::*;
use crate::import::preview::tests::profile;

fn library() -> (tempfile::TempDir, Library) {
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    (directory, library)
}

fn origin(report: &ImportReport) -> String {
    match &report.session.source {
        SessionSource::Hermes { session_id, .. } => session_id.clone(),
        other => panic!("not a Hermes import: {other:?}"),
    }
}

#[test]
fn a_reviewed_plan_brings_projects_and_conversations_and_reports_the_rest() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_hermes_profile(&fixture.root).unwrap();
    let report = library
        .import_hermes_profile(&fixture.root, &preview)
        .unwrap();

    let names: Vec<_> = report
        .projects
        .iter()
        .map(|project| project.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["Site", "Tools"],
        "only folders that exist become projects"
    );
    let mut imported: Vec<_> = report.conversations.iter().map(origin).collect();
    imported.sort();
    assert_eq!(
        imported,
        ["branch", "root"],
        "a continuation joins its conversation; a subagent run stays behind"
    );

    let root = report
        .conversations
        .iter()
        .find(|report| origin(report) == "root")
        .unwrap();
    let site = report
        .projects
        .iter()
        .find(|project| project.name == "Site")
        .unwrap();
    assert_eq!(root.session.project_id.as_deref(), Some(site.id.as_str()));
    assert_eq!(
        library
            .workspace_for_session(&root.session.id)
            .unwrap()
            .as_deref(),
        Some(site.path.as_path())
    );
    let branch = report
        .conversations
        .iter()
        .find(|report| origin(report) == "branch")
        .unwrap();
    assert_eq!(
        branch.session.project_id, None,
        "a conversation with no project folder is unassigned"
    );

    let pending: Vec<_> = report.pending.iter().map(|item| item.kind).collect();
    for kind in [
        PreviewKind::Attachment,
        PreviewKind::Persona,
        PreviewKind::Skill,
        PreviewKind::Routine,
        PreviewKind::Credential,
    ] {
        assert!(
            pending.contains(&kind),
            "{kind:?} is reported as pending: {pending:?}"
        );
    }
    assert!(
        report
            .pending
            .iter()
            .all(|item| item.disposition != Disposition::Skip)
    );
}

#[test]
fn importing_again_reuses_what_the_first_import_made() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_hermes_profile(&fixture.root).unwrap();
    let first = library
        .import_hermes_profile(&fixture.root, &preview)
        .unwrap();
    let second = library
        .import_hermes_profile(&fixture.root, &preview)
        .unwrap();

    assert!(
        second
            .conversations
            .iter()
            .all(|report| report.already_imported)
    );
    let ids = |report: &ProfileImportReport| {
        let mut ids: Vec<_> = report
            .conversations
            .iter()
            .map(|report| report.session.id.clone())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&first), ids(&second));
    assert_eq!(
        library.sessions(None).unwrap().len(),
        first.conversations.len()
    );
    assert_eq!(library.projects().unwrap(), first.projects);
}

#[test]
fn a_folder_already_in_the_library_keeps_its_project_and_name() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_hermes_profile(&fixture.root).unwrap();
    let folder = preview
        .items
        .iter()
        .find(|item| item.kind == PreviewKind::Project && item.label == "Site")
        .unwrap()
        .folders[0]
        .clone();
    let mine = library
        .create_project(&folder, Some("My site"), false)
        .unwrap();
    let report = library
        .import_hermes_profile(&fixture.root, &preview)
        .unwrap();
    assert!(report.projects.contains(&mine));
    assert_eq!(library.projects().unwrap().len(), 2);
}

#[test]
fn a_profile_that_changed_since_its_preview_is_not_imported() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_hermes_profile(&fixture.root).unwrap();
    fs::create_dir_all(fixture.root.join("skills/new")).unwrap();
    fs::write(
        fixture.root.join("skills/new/SKILL.md"),
        "---\nname: new\n---\n",
    )
    .unwrap();
    let error = library
        .import_hermes_profile(&fixture.root, &preview)
        .unwrap_err();
    assert!(
        error.to_string().contains("changed after it was previewed"),
        "{error:#}"
    );
    assert!(library.sessions(None).unwrap().is_empty());
    assert!(library.projects().unwrap().is_empty());
}
