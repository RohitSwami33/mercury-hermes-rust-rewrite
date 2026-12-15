use super::*;
use crate::import::preview::tests::profile;

const JOBS: &str = r#"{"jobs":[
  {"id":"brief","name":"Morning brief","prompt":"Summarize my inbox","schedule":{"kind":"cron","expr":"0 8 * * *","display":"0 8 * * *"},
   "timezone":"America/New_York","deliver":"telegram:123","workdir":"/no/such/folder","model":"fixture-model","provider":"fixture","catch_up":false,"grace_minutes":15,"repeat":{"times":3,"completed":1}},
  {"id":"pulse","prompt":"Check the build","schedule":{"kind":"interval","minutes":30,"display":"every 30m"},"deliver":"local","workdir":"WORKDIR"},
  {"id":"once","name":"Renew","prompt":"Renew the domain","schedule":{"kind":"once","run_at":"2031-01-01T09:00:00Z","display":"once"}},
  {"id":"silent","prompt":"Ping","schedule":"every 1h","no_agent":true},
  {"id":"odd","prompt":"Odd","schedule":{"kind":"lunar"}},
  {"id":"bare","prompt":"Bare"},
  {"id":"watch","prompt":"Report changes","schedule":"every 5m","script":"watch.sh"},
  {"id":"empty","name":"No prompt","schedule":"0 9 * * *"},
  {"id":"twin","name":"Morning brief","prompt":"Summarize my calendar","schedule":"0 8 * * *"}
]}"#;

fn import(library: &Library, root: &Path) -> ProfileImportReport {
    let preview = preview_upstream_profile(root).unwrap();
    library.import_upstream_profile(root, &preview).unwrap()
}

fn reason<'a>(report: &'a ProfileImportReport, label: &str) -> &'a str {
    report
        .pending
        .iter()
        .find(|item| item.label == label)
        .map(|item| item.reason.as_str())
        .unwrap()
}

#[test]
fn routines_arrive_paused_and_never_run_before_they_are_resumed() {
    let fixture = profile();
    let workdir = fixture.root.join("memories");
    let path = serde_json::to_string(&workdir.display().to_string()).unwrap();
    let jobs = JOBS.replace("\"WORKDIR\"", &path);
    fs::write(fixture.root.join("cron/jobs.json"), jobs).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();

    let first = import(&library, &fixture.root);
    let labels: Vec<&str> = first
        .routines
        .iter()
        .map(|(item, _)| item.label.as_str())
        .collect();
    // The twin shares a name and schedule with the brief but asks for something else.
    assert_eq!(labels, ["Morning brief", "pulse", "Renew", "Morning brief"]);
    let brief = &first.routines[0].0.reason;
    assert!(
        brief.starts_with("Imported paused")
            && brief.contains("telegram:123")
            && brief.contains("/no/such/folder"),
        "{brief}"
    );
    assert!(reason(&first, "watch").contains("runs a script"));
    assert!(reason(&first, "No prompt").contains("no prompt"));
    assert!(reason(&first, "silent").contains("runs a script"));
    assert!(reason(&first, "odd").contains("not one Mercury reads"));
    assert!(reason(&first, "bare").contains("no schedule"));
    let pulse = &first.routines[1].0.reason;
    assert!(
        !pulse.contains("delivered to") && !pulse.contains("working folder"),
        "{pulse}"
    );

    let store = Store::open_view(library.root()).unwrap();
    let jobs = store.jobs().unwrap();
    assert_eq!(jobs.len(), 4);
    let draft = jobs
        .iter()
        .find(|job| job.prompt == "Summarize my inbox")
        .unwrap()
        .draft();
    assert!(draft.paused);
    assert_eq!(
        (
            draft.schedule.as_str(),
            draft.timezone.as_str(),
            draft.deliver.as_str()
        ),
        ("0 8 * * *", "America/New_York", "local")
    );
    assert_eq!(
        (
            draft.model.as_deref(),
            draft.provider.as_deref(),
            draft.repeat,
            draft.workdir
        ),
        (Some("fixture-model"), Some("fixture"), Some(3), None)
    );
    assert_eq!(
        (draft.catch_up, draft.grace_minutes),
        (Some(false), Some(15))
    );
    let pulse = jobs
        .iter()
        .find(|job| job.prompt == "Check the build")
        .unwrap()
        .draft();
    assert_eq!(
        (pulse.schedule.as_str(), pulse.timezone.as_str()),
        ("every 30m", "UTC")
    );
    assert_eq!(
        pulse.workdir.map(|folder| folder.canonicalize().unwrap()),
        Some(workdir.canonicalize().unwrap())
    );
    let renew = jobs.iter().find(|job| job.name == "Renew").unwrap().draft();
    assert!(
        renew.schedule.starts_with("2031-01-01"),
        "{}",
        renew.schedule
    );

    // Opened again before anyone resumes them, nothing is due, even days later.
    drop(store);
    let reopened = Store::open(library.root()).unwrap();
    assert!(
        reopened
            .claim_due(chrono::Utc::now() + chrono::Duration::days(3))
            .unwrap()
            .is_empty()
    );

    // Importing again adds nothing.
    let second = import(&library, &fixture.root);
    let ids = |report: &ProfileImportReport| {
        report
            .routines
            .iter()
            .map(|(_, id)| id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&second), ids(&first));
    assert!(
        second
            .routines
            .iter()
            .all(|(item, _)| item.reason.starts_with("Already imported"))
    );
    assert_eq!(reopened.jobs().unwrap().len(), 4);
}

#[test]
fn review_plan_matches_inactive_state_and_only_explicit_revision_bound_activation_can_run() {
    let source = profile();
    let folder = &source.root;
    let config = r#"
model:
  default: primary-v1
  provider: test-cloud
  api_key: sk-never-present-123
  base_url: https://user:secret-canary@provider.invalid
fallback_providers:
  - model: second-v2
    provider: backup-cloud
    token: fallback-canary
    headers: {Authorization: private-canary}
skills:
  disabled: [off]
"#;
    fs::write(folder.join("config.yaml"), config).unwrap();
    for name in ["release-notes", "off"] {
        let path = folder.join("skills/writing").join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"),format!("---\nname: {name}\ndescription: Draft release notes\n---\nUse the reviewed guide.\n")).unwrap();
    }
    fs::create_dir_all(folder.join("plugins/local-only")).unwrap();
    fs::write(folder.join("plugins/local-only/manifest.json"), "{}").unwrap();
    fs::write(folder.join("cron/jobs.json"),r#"{"jobs":[
       {"id":"daily","name":"Digest","schedule":"0 8 * * *","timezone":"Asia/Tokyo","prompt":"Summarize","deliver":"telegram:123","model":"old","provider":"previous"},
       {"id":"unsafe","name":"Other","schedule":"every 1h","prompt":"Read","deliver":"https://example.invalid/webhook-canary?token=secret-canary"},
       {"id":"executable","name":"Script","prompt":"Check","schedule":"every 5m","script":"never-run"}
    ]}"#).unwrap();
    let preview = preview_upstream_profile(folder).unwrap();
    let item = |name: &str| {
        preview
            .items
            .iter()
            .find(|item| item.label == name)
            .unwrap()
    };
    assert_eq!(item("writing/off").disposition, Disposition::Skip);
    assert!(item("writing/release-notes").reason.contains("review"));
    assert!(item("Script").destination.is_none());
    assert!(item("Other").reason.contains("inactive"));
    assert!(item("Digest").reason.contains("Asia/Tokyo"));
    assert!(item("Digest").reason.contains("telegram:123"));
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("native");
    let library = Library::open(&root).unwrap();
    let report = library.import_upstream_profile(folder, &preview).unwrap();
    for route in [
        "primary-v1 through test-cloud",
        "second-v2 through backup-cloud",
    ] {
        assert!(item("config.yaml").reason.contains(route));
        assert!(reason(&report, "model").contains(route));
    }
    let public = format!("{preview:?}{report:?}");
    for secret in [
        "sk-never-present",
        "secret-canary",
        "fallback-canary",
        "private-canary",
        "webhook-canary",
        "sk-synthetic-secret-value",
    ] {
        assert!(
            !public.contains(secret),
            "A credential reached the plan or report"
        );
    }
    assert_eq!(report.reviews.len(), 1);
    assert_eq!(report.reviews[0].0.label, "writing/release-notes");
    assert_eq!(report.routines.len(), 2);
    assert_eq!(report.routines[0].0.reason, item("Digest").reason);
    assert!(reason(&report, "Script").contains("script"));
    assert!(!root.join("plugins/local-only").exists());
    assert_eq!(
        fs::read_to_string(root.join("SOUL.md")).unwrap(),
        "Be brief.\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("memories/MEMORY.md")).unwrap(),
        "Uses tabs.\n"
    );
    let id = &report.routines[0].1;
    drop(library);
    let now = chrono::Utc::now();
    for _ in 0..2 {
        let reopened = Library::open(&root).unwrap();
        let store = Store::open(reopened.root()).unwrap();
        assert!(
            store
                .jobs()
                .unwrap()
                .iter()
                .all(|job| job.import_review_pending()
                    && !job.enabled
                    && job.deliver == "local"
                    && job.next_run_at.is_none())
        );
        assert!(
            store
                .claim_due(now + chrono::Duration::days(7))
                .unwrap()
                .is_empty()
        );
        assert!(store.resume(id, now).is_err());
        assert!(store.claim_now(id, now).is_err());
        let mut draft = store
            .jobs()
            .unwrap()
            .into_iter()
            .find(|j| j.id == *id)
            .unwrap()
            .draft();
        draft.paused = false;
        assert!(store.update(id, draft.clone(), now).is_err());
        draft.paused = true;
        draft.script = "never-run".into();
        assert!(store.update(id, draft, now).is_err());
    }
    let store = Store::open_view(&root).unwrap();
    let job = store
        .jobs()
        .unwrap()
        .into_iter()
        .find(|j| j.id == *id)
        .unwrap();
    let revised = store.update(id, job.draft(), now).unwrap();
    assert!(
        store
            .activate_import_locally(id, job.definition_revision, now)
            .is_err()
    );
    let active = store
        .activate_import_locally(id, revised.definition_revision, now)
        .unwrap();
    assert!(active.enabled && !active.import_review_pending() && active.next_run_at.is_some());
    assert!(active.provider.is_none() && active.model.is_none());
    assert_eq!(active.deliver, "local");
    assert_eq!(active.timezone(), "Asia/Tokyo");
    assert_eq!(
        store.jobs().unwrap().iter().filter(|j| j.enabled).count(),
        1
    );
}

#[test]
fn review_titles_exclude_links_control_characters_and_credentials() {
    assert!(display_name("Résumé – morning report"));
    for title in [
        "link https://example.test/alerts",
        "report\nnext",
        "BeArEr value",
        "task TOKEN=value",
        "send sk-example",
        "ghp_example",
        "Api_Key=value",
    ] {
        assert!(!display_name(title), "{title:?}");
    }
}

#[test]
fn routine_preview_enforces_independent_name_and_prompt_byte_limits() {
    let at_limit = serde_json::json!({
        "schedule": "every 10m",
        "name": "é".repeat(120),
        "prompt": "é".repeat(32_768),
    });
    let (draft, _) = routine_draft(&at_limit, false).unwrap();
    assert_eq!(draft.prompt.len(), 65_536);
    for field in ["name", "prompt"] {
        let mut over = at_limit.clone();
        over[field] = format!("{}x", at_limit[field].as_str().unwrap()).into();
        assert_eq!(
            preview_reason(&over).unwrap_err(),
            "Shorten the prompt or name before importing",
            "{field}"
        );
    }
}
