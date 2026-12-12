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
