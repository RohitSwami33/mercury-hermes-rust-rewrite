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
fn messaging_import_retains_binding_references_without_activating_or_copying_values() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(
        root.join("config.yaml"),
        r#"
gateway:
  platforms:
    feishu: {enabled: true, extra: {domain: private, home_channel: private}}
  weixin: {enabled: false, token: private, allowed_users: [private], dm_policy: pairing, group_policy: private}
  wecom_callback: {enabled: true}
platforms:
  qqbot: {app_id: private, group_allowed_users: [private]}
  lark: {enabled: false}
plugins:
  disabled: [platforms/weixin]
  enabled: [qqbot-platform]
"#,
    )
    .unwrap();
    fs::write(
        root.join("gateway.json"),
        r#"{"platforms":{"qqbot":{"home_channel":"private"}}}"#,
    )
    .unwrap();
    fs::write(root.join(".env"), "FEISHU_APP_SECRET=private\nLARK_APP_ID=private\nWEIXIN_TOKEN=private\nQQ_CLIENT_SECRET=private\nQQBOT_HOME_CHANNEL=private\nDINGTALK_CLIENT_ID=private\n").unwrap();
    fs::create_dir_all(root.join("plugins/yuanbao")).unwrap();
    let preview = preview_upstream_profile(root).unwrap();
    assert!(!serde_json::to_string(&preview).unwrap().contains("private"));
    let (_dir, library) = library();
    let report = library.import_upstream_profile(root, &preview).unwrap();
    let rows = &report.pending;
    assert!(!serde_json::to_string(rows).unwrap().contains("private"));
    assert_eq!(
        rows.iter()
            .filter(|r| r.origin.starts_with("upstream:platform:"))
            .count(),
        6
    );
    for (key, expected) in [
        (
            "feishu",
            &[
                "gateway.platforms.feishu (enabled, home_channel, domain)",
                "platforms.lark (disabled)",
            ][..],
        ),
        (
            "weixin",
            &[
                "gateway.weixin (disabled, allowed_users count=1, dm_policy=pairing, group_policy)",
                "plugins.disabled",
            ],
        ),
        (
            "qqbot",
            &[
                "platforms.qqbot (group_allowed_users count=1, app_id)",
                "gateway.json platforms.qqbot (home_channel)",
                "plugins.enabled",
            ],
        ),
        ("wecom_callback", &["gateway.wecom_callback", "Labs"]),
        ("dingtalk", &[".env", "Labs"]),
        ("yuanbao", &["plugins/yuanbao", "Labs"]),
    ] {
        let row = rows
            .iter()
            .find(|r| r.origin == format!("upstream:platform:{key}"))
            .unwrap();
        assert_eq!(row.disposition, Disposition::Skip);
        assert!(row.destination.is_none());
        assert!(row.reason.contains("inactive"));
        assert!(
            expected.iter().all(|s| row.reason.contains(s)),
            "{}",
            row.reason
        );
        assert_eq!(
            row.reason.contains("Package not installed"),
            !row.reason.contains("Labs")
        );
    }
    for var in [
        "FEISHU_APP_SECRET",
        "LARK_APP_ID",
        "WEIXIN_TOKEN",
        "QQ_CLIENT_SECRET",
        "QQBOT_HOME_CHANNEL",
    ] {
        let secret = rows.iter().find(|r| r.label == var).unwrap();
        assert_eq!(secret.disposition, Disposition::SignIn);
        assert!(secret.reason.contains("Review"));
    }
    for path in [
        ".env",
        "plugins",
        "messaging-platforms.json",
        "gateway.json",
    ] {
        assert!(!library.root().join(path).exists(), "{path}");
    }
    fs::write(root.join("gateway.json"), "{}").unwrap();
    assert!(library.import_upstream_profile(root, &preview).is_err());
}

#[test]
fn messaging_review_reports_invalid_gateway_shapes_and_ignores_unrelated_plugins() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(root.join("config.yaml"), "plugins: {enabled: [unrelated]}").unwrap();
    fs::write(root.join(".env"), "export\tQQ_APP_ID=private\nexported=other").unwrap();
    let (_dir, target) = library();
    for (gateway, invalid) in [("[]", true), (r#"{"platforms":[]}"#, true), ("{}", false)] {
        fs::write(root.join("gateway.json"), gateway).unwrap();
        let preview = preview_upstream_profile(root).unwrap();
        let report = target.import_upstream_profile(root, &preview).unwrap();
        let rows = report.pending;
        assert_eq!(rows.iter().any(|i| i.label == "gateway.json"), invalid);
        assert!(rows.iter().any(|i| i.label == "QQ_APP_ID"));
        assert!(rows.iter().any(|i| i.label == "exported"));
        assert!(!rows.iter().any(|i| i.reason.contains("plugins.enabled")));
        let bindings: Vec<_> = rows.iter().filter_map(|i| i.origin.strip_prefix("upstream:platform:")).collect();
        assert_eq!(bindings, ["qqbot"]);
    }
}

#[test]
fn messaging_review_redacts_multiline_credentials_and_detects_policy_changes() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    let config = root.join("config.yaml");
    fs::write(
        &config,
        "plugins: {disabled: [platforms/lark]}\ngateway: {weixin: {dm_policy: allowlist}}",
    )
    .unwrap();
    fs::create_dir_all(root.join("plugins/lark")).unwrap();
    fs::write(root.join("gateway.json"), "{private").unwrap();
    fs::write(
        root.join(".env"),
        r#"WEIXIN_TOKEN="first\"part
private==
last"
OTHER='test
private2=='
PUBLIC=ok
"#,
    )
    .unwrap();
    let preview = preview_upstream_profile(root).unwrap();
    let (_directory, target) = library();
    let report = target.import_upstream_profile(root, &preview).unwrap();
    for items in [&preview.items, &report.pending] {
        assert!(!serde_json::to_string(items).unwrap().contains("private"));
        assert!(items.iter().any(|i| i.origin == "upstream:secret:PUBLIC"));
        assert!(
            items
                .iter()
                .any(|i| i.label == "gateway.json" && i.reason.contains("Correct"))
        );
        assert!(items.iter().any(|i| i.reason.contains("plugins/lark") && i.reason.contains("plugins.disabled")));
    }
    fs::write(
        config,
        "plugins: {disabled: [platforms/lark]}\ngateway: {weixin: {dm_policy: open}}",
    )
    .unwrap();
    assert!(target.import_upstream_profile(root, &preview).is_err());
}

#[test]
fn messaging_review_uses_only_this_profiles_catalog_and_verified_installation() {
    use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource, updates};
    let source = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("config.yaml"),
        "plugins: {enabled: [feishu]}",
    )
    .unwrap();
    let preview = preview_upstream_profile(source.path()).unwrap();
    let reason = |target: &Library| {
        target
            .import_upstream_profile(source.path(), &preview)
            .unwrap()
            .pending
            .into_iter()
            .find(|r| r.origin == "upstream:platform:feishu")
            .unwrap()
            .reason
    };
    let (_dir, target) = library();
    let root = target.root();
    let checkout = root.join("plugins/feishu");
    fs::create_dir_all(&checkout).unwrap();
    let index = root.join("plugins/installed.json");
    fs::write(&index, "invalid").unwrap();
    assert!(reason(&target).contains("Cannot verify"));
    let row = updates::catalog(root)
        .into_iter()
        .find(|r| r.name == "feishu")
        .unwrap();
    let pin = PluginSource::from_catalog(&row.entry).unwrap();
    fs::write(checkout.join("plugin.json"), r#"{"name":"feishu"}"#).unwrap();
    let mut plugin = Installed {
        name: row.name,
        sha: pin.commit.clone(),
        provenance: Some(PluginProvenance::capture(pin, &checkout, &[], None).unwrap()),
        ..Installed::default()
    };
    for (enabled, expected) in [(false, "stays disabled"), (true, "already enabled")] {
        plugin.enabled = enabled;
        let bytes = serde_json::to_vec(&[&plugin]).unwrap();
        fs::write(&index, &bytes).unwrap();
        assert!(reason(&target).contains(expected));
        assert_eq!(fs::read(&index).unwrap(), bytes);
    }
    let (_other, other) = library();
    assert!(reason(&other).contains("Package not installed"));
    let mut previous = plugin.clone();
    previous.sha = "1".repeat(40);
    previous.provenance.as_mut().unwrap().source.commit = previous.sha.clone();
    assert_eq!(mercury_engine::plugins::provenance_status(root, &previous).state,
        mercury_engine::plugins::ProvenanceState::Trusted);
    fs::write(&index, serde_json::to_vec(&[previous]).unwrap()).unwrap();
    assert!(reason(&target).contains("Check the catalog pin"));
    fs::write(&index, serde_json::to_vec(&[plugin]).unwrap()).unwrap();
    fs::write(checkout.join("changed"), "drift").unwrap();
    assert!(reason(&target).contains("Check the catalog pin"));
    updates::save_status(
        root,
        &updates::Status {
            withdrawn: vec![updates::Withdrawn {
                name: "feishu".into(),
                reason: String::new(),
            }],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(reason(&target).contains("Package unavailable in this profile's catalog"));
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
