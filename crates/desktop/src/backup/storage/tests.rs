use super::*;
use crate::backup;
use iced::futures::StreamExt;

async fn finish(task: Task<Action>) -> Action {
    let mut stream = iced_runtime::task::into_stream(task).unwrap();
    while let Some(event) = stream.next().await {
        if let iced_runtime::Action::Output(action) = event {
            return action;
        }
    }
    panic!("no measurement result")
}

#[tokio::test]
async fn measuring_is_explicit_and_does_not_block_or_replace_a_backup_result() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    std::fs::create_dir(tmp.path().join("uploads")).unwrap();
    std::fs::write(tmp.path().join("uploads/web-fresh"), [0; 1024]).unwrap();
    let mut backup = backup::State {
        result: Some("Backup complete".into()),
        ..Default::default()
    };
    let none = backup.update(Action::MeasureStorage, None, false);
    assert!(iced_runtime::task::into_stream(none).is_none());
    let _ = backup.storage.view(None, true, false);
    backup.busy = true;
    let _ = backup.update(Action::MeasureStorage, Some(lib.clone()), false);
    assert!(matches!(backup.storage, State::Idle));
    backup.busy = false;
    let task = backup.update(Action::MeasureStorage, Some(lib.clone()), true);
    assert!(matches!(backup.storage, State::Measuring(_)));
    let _ = backup.storage.view(Some(&lib), true, false);
    let second = backup.update(Action::MeasureStorage, Some(lib.clone()), true);
    assert!(iced_runtime::task::into_stream(second).is_none());
    let action = finish(task).await;
    assert_eq!(format!("{action:?}"), "StorageMeasured");
    let _ = backup.update(action, Some(lib.clone()), false);
    let State::Ready(reading) = &backup.storage else {
        panic!("missing breakdown")
    };
    let report = reading.report.as_ref().unwrap();
    assert_eq!(
        report.uploads,
        StorageTally {
            files: 1,
            bytes: 1024
        }
    );
    assert_eq!(backup.result.as_deref(), Some("Backup complete"));
    assert!(!backup.busy && backup.error.is_none());
    let _ = backup.storage.view(Some(&lib), false, false);
    std::fs::write(tmp.path().join("uploads/web-fresh"), [0; 3]).unwrap();
    let task = backup.update(Action::MeasureStorage, Some(lib.clone()), false);
    let _ = backup.update(finish(task).await, Some(lib), false);
    let State::Ready(reading) = &backup.storage else {
        panic!("missing refresh")
    };
    assert_eq!(reading.report.as_ref().unwrap().uploads.bytes, 3);
}

#[tokio::test]
async fn late_or_replayed_measurements_cannot_cross_an_agent_switch() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Library::open(tmp.path()).unwrap();
    let b = Library::open(a.create_profile("studio").unwrap().path).unwrap();
    let mut state = State::default();
    let first = state.measure(Some(a.clone()));
    let second = state.measure(Some(b.clone()));
    let third = state.measure(Some(a.clone()));
    for old in [first, second] {
        let Action::StorageMeasured(reading) = finish(old).await else {
            unreachable!()
        };
        state.accept(reading, Some(&a));
        assert!(matches!(state, State::Measuring(_)));
    }
    let Action::StorageMeasured(latest) = finish(third).await else {
        unreachable!()
    };
    state.accept(latest.clone(), Some(&a));
    assert!(matches!(state.current(Some(&a)), State::Ready(_)));
    assert!(matches!(state.current(Some(&b)), State::Idle));
    assert!(matches!(state.current(None), State::Idle));
    let next = state.measure(Some(b.clone()));
    state.accept(latest, Some(&b));
    assert!(matches!(state, State::Measuring(_)));
    let Action::StorageMeasured(done) = finish(next).await else {
        unreachable!()
    };
    state.accept(done, Some(&a));
    assert!(matches!(state, State::Idle));
}

#[tokio::test]
async fn a_retired_home_has_a_private_retryable_error() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = Library::open(tmp.path()).unwrap();
    let old = Library::open(registry.create_profile("lab").unwrap().path).unwrap();
    let mut state = State::default();
    registry.delete_profile("lab").unwrap();
    let action = finish(state.measure(Some(old.clone()))).await;
    assert_eq!(format!("{action:?}"), "StorageMeasured");
    let Action::StorageMeasured(reading) = action else {
        unreachable!()
    };
    assert!(reading.report.is_none());
    state.accept(reading, Some(&old));
    let _ = state.view(Some(&old), false, false);
    let new = Library::open(registry.create_profile("lab").unwrap().path).unwrap();
    assert!(matches!(state.current(Some(&new)), State::Idle));
    let result = finish(state.measure(Some(new.clone()))).await;
    let Action::StorageMeasured(reading) = result else {
        unreachable!()
    };
    assert!(reading.report.is_some());
}

#[test]
fn storage_sizes_use_binary_units_and_handle_empty_and_large_profiles() {
    assert_eq!(describe(StorageTally::default()), "0 B · 0 files");
    assert_eq!(
        describe(StorageTally {
            files: 1,
            bytes: 1023
        }),
        "1023 B · 1 file"
    );
    assert_eq!(size(1024), "1.0 KiB");
    assert_eq!(size(1536), "1.5 KiB");
    assert_eq!(size(1 << 20), "1.0 MiB");
    assert_eq!(size(1 << 30), "1.0 GiB");
    assert_eq!(size(1 << 40), "1.0 TiB");
    assert_eq!(size(1 << 50), "1.0 PiB");
    assert_eq!(size(u64::MAX), "16.0 EiB");
}
