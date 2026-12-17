use super::*;
use iced::futures::StreamExt;
use std::path::Path;

fn backup(dir: &Path) -> State {
    let source = Library::open(dir.join("source")).unwrap();
    source.create_session(None, Some("Once")).unwrap();
    let path = dir.join("backup.json");
    source.export_native_backup(&path).unwrap();
    State {
        source_path: path.to_str().unwrap().to_owned(),
        ..Default::default()
    }
}

async fn finish(task: Task<Action>) -> Action {
    let mut events = iced_runtime::task::into_stream(task).unwrap();
    while let Some(event) = events.next().await {
        if let iced_runtime::Action::Output(action) = event {
            return action;
        }
    }
    panic!("missing backup reply")
}

#[tokio::test]
async fn inspection_and_confirmation_must_stay_in_the_reviewed_profile() {
    let dir = tempfile::tempdir().unwrap();
    let a = Library::open(dir.path().join("a")).unwrap();
    let b = Library::open(dir.path().join("b")).unwrap();
    let mut state = backup(dir.path());
    let inspect = state.update(Action::Inspect, Some(a.clone()), false);
    let busy = state.update(Action::Inspect, Some(a.clone()), false);
    assert!(iced_runtime::task::into_stream(busy).is_none());
    let old = finish(inspect).await;
    assert_eq!(format!("{old:?}"), "NativeBackupInspected");
    let _ = state.update(old, Some(b.clone()), false);
    assert!(!state.busy && state.plan.is_none());
    let inspected = finish(state.update(Action::Inspect, Some(a.clone()), false)).await;
    let _ = state.update(inspected, Some(a.clone()), false);
    assert_eq!(state.plan.as_ref().unwrap().summary().sessions, 1);
    let ignored = state.update(Action::Import, Some(b.clone()), false);
    assert!(iced_runtime::task::into_stream(ignored).is_none());
    assert!(state.plan.is_none() && state.error.is_some());
    assert!(a.sessions(None).unwrap().is_empty());
    assert!(b.sessions(None).unwrap().is_empty());
}

#[tokio::test]
async fn an_old_report_cannot_finish_a_new_request_or_refresh_the_wrong_profile() {
    let dir = tempfile::tempdir().unwrap();
    let a = Library::open(dir.path().join("a")).unwrap();
    let b = Library::open(dir.path().join("b")).unwrap();
    let mut state = backup(dir.path());
    let inspected = finish(state.update(Action::Inspect, Some(a.clone()), false)).await;
    let _ = state.update(inspected, Some(a.clone()), false);
    let task = state.update(Action::Import, Some(a.clone()), false);
    let duplicate = state.update(Action::Import, Some(a.clone()), false);
    assert!(iced_runtime::task::into_stream(duplicate).is_none());
    let report = finish(task).await;
    assert_eq!(format!("{report:?}"), "NativeBackupImported");
    assert!(state.imported(&report, Some(&a)));
    assert!(!state.imported(&report, Some(&b)));
    assert!(!state.imported(&report, None));
    let _ = state.update(report.clone(), Some(b.clone()), false);
    assert!(!state.busy && state.result.is_none() && state.plan.is_none());
    assert!(b.sessions(None).unwrap().is_empty());
    let fresh = state.update(Action::Inspect, Some(a.clone()), false);
    let _ = state.update(report, Some(a.clone()), false);
    assert!(state.busy && state.result.is_none());
    let _ = state.update(finish(fresh).await, Some(a.clone()), false);
    let retry = finish(state.update(Action::Import, Some(a.clone()), false)).await;
    let _ = state.update(retry, Some(a.clone()), false);
    assert!(state.result.unwrap().contains("Imported 1 conversations"));
    assert_eq!(a.sessions(None).unwrap().len(), 1);
}

#[tokio::test]
async fn importing_requires_an_idle_profile_and_an_available_destination() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = backup(dir.path());
    let no_profile = state.update(Action::Inspect, None, false);
    assert!(iced_runtime::task::into_stream(no_profile).is_none());
    assert!(state.error.is_some() && !state.busy);
    let library = Library::open(dir.path().join("target")).unwrap();
    let inspected = finish(state.update(Action::Inspect, Some(library.clone()), false)).await;
    let _ = state.update(inspected, Some(library.clone()), false);
    let running = state.update(Action::Import, Some(library.clone()), true);
    assert!(iced_runtime::task::into_stream(running).is_none());
    assert!(state.plan.is_some() && state.error.is_some());
    assert!(library.sessions(None).unwrap().is_empty());
}

#[tokio::test]
async fn an_export_can_be_inspected_for_an_independent_restore() {
    let dir = tempfile::tempdir().unwrap();
    let source = Library::open(dir.path().join("source")).unwrap();
    source.create_session(None, Some("First")).unwrap();
    let path = dir.path().join("test.json").to_str().unwrap().to_owned();
    let mut state = State::default();
    let _ = state.update(
        Action::ExportPath(path.clone()),
        Some(source.clone()),
        false,
    );
    let done = finish(state.update(Action::Export, Some(source.clone()), false)).await;
    let _ = state.update(done, Some(source), false);
    assert!(!state.busy);
    assert!(state.result.as_deref().unwrap().contains(&path));
    let target = Library::open(dir.path().join("destination")).unwrap();
    let _ = state.update(Action::SourcePath(path), Some(target.clone()), false);
    let ready = finish(state.update(Action::Inspect, Some(target.clone()), false)).await;
    let _ = state.update(ready, Some(target), false);
    assert_eq!(state.plan.unwrap().summary().sessions, 1);
}

#[test]
fn a_late_report_cannot_refresh_a_recreated_profile_with_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Library::open(dir.path()).unwrap();
    let path = owner.create_profile("work").unwrap().path;
    let mut state = State::default();
    let request = state.start(&Library::open(&path).unwrap(), "Importing backup…").unwrap();
    owner.delete_profile("work").unwrap();
    owner.create_profile("work").unwrap();
    let current = Library::open(&path).unwrap();
    let old = Action::Imported(
        request,
        Ok(NativeRestoreReport {
            sessions: 1,
            recovery_directory: path,
        }),
    );
    assert!(!state.imported(&old, Some(&current)));
    let _ = state.update(old, Some(current), false);
    assert!(state.result.is_none() && !state.busy);
}

#[tokio::test]
async fn a_replaced_default_home_rejects_the_real_import_reply_and_clears_busy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("home");
    let original = Library::open(&path).unwrap();
    let mut state = backup(dir.path());
    let inspected = finish(state.update(Action::Inspect, Some(original.clone()), false)).await;
    let _ = state.update(inspected, Some(original.clone()), false);
    let action = finish(state.update(Action::Import, Some(original.clone()), false)).await;
    assert!(state.imported(&action, Some(&original)));
    assert!(state.busy);
    std::fs::rename(&path, dir.path().join("retired")).unwrap();
    let current = Library::open(&path).unwrap();
    assert_eq!(current.root(), original.root());
    assert_eq!(current.identity(), None);
    assert!(!state.imported(&action, Some(&current)));
    let _ = state.update(action, Some(current.clone()), false);
    assert!(!state.busy);
    assert!(state.plan.is_none() && state.result.is_none() && state.error.is_none());
    assert!(current.sessions(None).unwrap().is_empty());
}

#[tokio::test]
async fn replacing_the_inspected_home_discards_the_preview_and_stale_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("home");
    let mut state = backup(dir.path());
    let original = Library::open(&path).unwrap();
    let old = finish(state.update(Action::Inspect, Some(original.clone()), false)).await;
    std::fs::rename(&path, dir.path().join("old")).unwrap();
    let current = Library::open(&path).unwrap();
    let _ = state.update(old, Some(current.clone()), false);
    assert!(!state.busy && state.plan.is_none() && state.error.is_none());
    let fresh = finish(state.update(Action::Inspect, Some(current.clone()), false)).await;
    let _ = state.update(fresh, Some(current.clone()), false);
    assert!(state.plan.as_ref().unwrap().is_for(&current));
    std::fs::rename(&path, dir.path().join("second")).unwrap();
    let replacement = Library::open(&path).unwrap();
    let invalid = state.update(Action::Import, Some(replacement.clone()), false);
    assert!(iced_runtime::task::into_stream(invalid).is_none());
    assert!(!state.busy && state.error.is_some() && state.plan.is_none());
    assert!(replacement.sessions(None).unwrap().is_empty());
}

#[test]
fn a_missing_home_does_not_start_inspection_or_stay_busy() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = backup(dir.path());
    let original = Library::open(dir.path().join("home")).unwrap();
    std::fs::rename(original.root(), dir.path().join("old")).unwrap();
    let task = state.update(Action::Inspect, Some(original), false);
    assert!(iced_runtime::task::into_stream(task).is_none());
    assert!(!state.busy && state.request.is_none() && state.error.is_some());
}
