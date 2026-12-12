use super::*;
use crate::import::preview::tests::profile;

fn library() -> (tempfile::TempDir, Library) {
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    (directory, library)
}

fn origin(report: &ImportReport) -> String {
    match &report.session.source {
        SessionSource::Upstream { session_id, .. } => session_id.clone(),
        other => panic!("not an upstream import: {other:?}"),
    }
}

#[test]
fn a_reviewed_plan_brings_projects_and_conversations_and_reports_the_rest() {
    let fixture = profile();
    fs::write(fixture.root.join("attachments/unlinked.txt"), "A file without a conversation reference").unwrap();
    let (_directory, library) = library();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let report = library
        .import_upstream_profile(&fixture.root, &preview)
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

    let directory = root.archive_path.parent().unwrap();
    let (history, _) = mercury_engine::read_conversation(directory).unwrap();
    let attachment = history.turns.iter().flat_map(|turn| &turn.attachments).next().unwrap();
    assert_eq!(attachment.name, "diagram.png");
    assert_eq!(attachment.data(directory).unwrap(), b"png bytes");
    assert!(!report.pending.iter().any(|item| item.origin == "upstream:file:attachments/diagram.png"));
    assert!(report.pending.iter().any(|item| item.origin == "upstream:file:attachments/unlinked.txt"));
    assert!(report.copied.iter().any(|item| item.kind == PreviewKind::Persona));

    let pending: Vec<_> = report.pending.iter().map(|item| item.kind).collect();
    for kind in [
        PreviewKind::Attachment,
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
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let first = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();
    let second = library
        .import_upstream_profile(&fixture.root, &preview)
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
    assert!(!second.pending.iter().any(|item| item.origin == "upstream:file:attachments/diagram.png"));
}

#[test]
fn changing_attachment_bytes_requires_review_again() {
    let fixture = profile();
    let (_directory, library) = library();
    let reviewed = preview_upstream_profile(&fixture.root).unwrap();
    fs::write(fixture.root.join("attachments/diagram.png"), "PNG BYTES").unwrap();

    let error = library.import_upstream_profile(&fixture.root, &reviewed).unwrap_err();
    assert!(error.to_string().contains("Review the new preview"));
    assert!(library.sessions(None).unwrap().is_empty());
}

#[test]
fn an_unavailable_workspace_can_be_remapped_to_a_local_project() {
    let fixture = profile();
    let (_directory, library) = library();
    let missing = fixture.root.join("missing-workspace");
    let replacement = fixture.root.join("replacement-workspace");
    fs::create_dir(&replacement).unwrap();
    let database = Connection::open(fixture.root.join("state.db")).unwrap();
    database.execute("UPDATE sessions SET cwd = ?1 WHERE id = 'branch'", [missing.to_str().unwrap()]).unwrap();
    drop(database);
    let reviewed = preview_upstream_profile(&fixture.root).unwrap();
    let branch = reviewed.items.iter().find(|item| item.origin == "upstream:session:branch").unwrap();
    assert_eq!(branch.workspace.as_deref(), Some(missing.as_path()));
    assert!(branch.reason.contains("Remap the unavailable workspace"));
    let first = library.import_upstream_profile(&fixture.root, &reviewed).unwrap();
    let first = first.conversations.iter().find(|report| origin(report) == "branch").unwrap();
    assert!(first.session.project_id.is_none());
    assert!(first.warnings.iter().any(|warning| warning.starts_with("Choose a replacement")));
    let directory = library.session_dir(&first.session.id).unwrap();
    let (before, _) = mercury_engine::read_conversation(&directory).unwrap();
    let replacements = BTreeMap::from([(missing, replacement.canonicalize().unwrap())]);
    let active = mercury_engine::Session::open(&directory).unwrap();
    let error = library.import_upstream_profile_with_workspaces(&fixture.root, &reviewed, &replacements).unwrap_err();
    assert!(format!("{error:#}").contains("Close the imported chat"));
    assert!(library.workspace_for_session(&first.session.id).unwrap().is_none());
    drop(active);

    let report = library.import_upstream_profile_with_workspaces(&fixture.root, &reviewed, &replacements).unwrap();
    let branch = report.conversations.iter().find(|report| origin(report) == "branch").unwrap();
    assert!(branch.warnings.iter().all(|warning| !warning.starts_with("Choose a replacement")));
    assert_eq!(library.workspace_for_session(&branch.session.id).unwrap(), Some(replacement.canonicalize().unwrap()));
    assert_eq!(branch.session.id, first.session.id);
    let project_id = branch.session.project_id.as_ref().unwrap();
    assert_eq!(report.projects.iter().filter(|project| &project.id == project_id).count(), 1);
    assert_eq!(mercury_engine::read_conversation(&directory).unwrap().0, before);

    let _active = mercury_engine::Session::open(&directory).unwrap();
    library.import_upstream_profile_with_workspaces(&fixture.root, &reviewed, &replacements).unwrap();
    library.import_upstream_profile(&fixture.root, &reviewed).unwrap();
    assert_eq!(library.workspace_for_session(&branch.session.id).unwrap(), Some(replacement.canonicalize().unwrap()));
}

#[test]
fn a_folder_already_in_the_library_keeps_its_project_and_name() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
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
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();
    assert!(report.projects.contains(&mine));
    assert_eq!(library.projects().unwrap().len(), 2);
}

#[test]
fn a_profile_that_changed_since_its_preview_is_not_imported() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    fs::create_dir_all(fixture.root.join("skills/new")).unwrap();
    fs::write(
        fixture.root.join("skills/new/SKILL.md"),
        "---\nname: new\n---\n",
    )
    .unwrap();
    let error = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap_err();
    assert!(
        error.to_string().contains("changed after it was previewed"),
        "{error:#}"
    );
    assert!(library.sessions(None).unwrap().is_empty());
    assert!(library.projects().unwrap().is_empty());
}
