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

#[test]
fn bars_use_bytes_and_empty_profiles_render_at_zero() {
    let empty = StorageTally::default();
    let segment = StorageTally {
        files: 5,
        bytes: 32,
    };
    let total = StorageTally {
        files: 6,
        bytes: 128,
    };
    assert_eq!(byte_share(empty, empty), 0.0);
    assert_eq!(byte_share(segment, total), 0.25);
    assert_eq!(byte_share(total, total), 1.0);
}

#[test]
fn storage_actions_follow_the_current_profile_and_backup_state() {
    use crate::interaction_tests::{click_label, isolated_ui_test};

    isolated_ui_test(|| {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let click = |state: &State, busy, label: &str| {
            click_label(state.view(Some(&lib), false, busy), label)
        };
        let enabled = |messages: Vec<Message>| {
            assert!(matches!(
                messages.as_slice(),
                [Message::Backup(Action::MeasureStorage)]
            ));
        };
        let idle = State::Idle;
        assert!(click_label(idle.view(None, false, false), "Measure").is_empty());
        assert!(click(&idle, true, "Measure").is_empty());
        enabled(click(&idle, false, "Measure"));
        let request = Arc::new(lib.clone());
        let measuring = State::Measuring(request.clone());
        assert!(click(&measuring, false, "Measuring…").is_empty());
        let mut reading = Reading {
            request,
            report: None,
            measured_at: chrono::Local::now(),
        };
        enabled(click(&State::Ready(reading.clone()), false, "Retry"));
        reading.report = Some(Arc::new(ProfileStorage::default()));
        let ready = State::Ready(reading);
        enabled(click(&ready, false, "Refresh"));
        assert!(click(&ready, true, "Refresh").is_empty());
    });
}

#[test]
fn cleanup_advice_only_appears_if_at_least_one_upload_is_eligible() {
    use crate::interaction_tests::{element_texts, isolated_ui_test};

    isolated_ui_test(|| {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        for files in [0, 1, 3] {
            let report = ProfileStorage {
                uploads: StorageTally {
                    files: 3,
                    bytes: 12,
                },
                expired_uploads: StorageTally {
                    files,
                    bytes: files * 4,
                },
                ..Default::default()
            };
            let state = State::Ready(Reading {
                request: Arc::new(lib.clone()),
                report: Some(Arc::new(report)),
                measured_at: chrono::Local::now(),
            });
            let labels = element_texts(state.view(Some(&lib), false, false));
            assert!(labels.iter().any(|s| s == "12 B · 3 files"));
            let advice = labels.iter().find(|s| s.contains("eligible for cleanup"));
            if files == 0 {
                assert!(advice.is_none());
            } else {
                assert!(
                    advice
                        .unwrap()
                        .contains(&format!("{} B · {files} file", files * 4))
                );
            }
        }
    });
}

#[test]
fn only_a_successful_restore_invalidates_an_existing_measurement() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut backup = backup::State {
        busy: true,
        storage: State::Ready(Reading {
            request: Arc::new(lib.clone()),
            report: Some(Arc::new(ProfileStorage::default())),
            measured_at: chrono::Local::now(),
        }),
        ..Default::default()
    };
    let request = backup.start(&lib, "Importing backup…").unwrap();
    let _ = backup.update(
        Action::Imported(request, Err("Read error".into())),
        Some(lib.clone()),
        false,
    );
    assert!(!backup.busy);
    assert_eq!(backup.error.as_deref(), Some("Read error"));
    assert!(matches!(backup.storage, State::Ready(_)));
    let request = backup.start(&lib, "Importing backup…").unwrap();
    let restored = mercury_library::NativeRestoreReport {
        sessions: 2,
        recovery_directory: tmp.path().join("recovery"),
    };
    let _ = backup.update(Action::Imported(request, Ok(restored)), Some(lib), false);
    assert!(!backup.busy && backup.error.is_none());
    assert!(backup.result.unwrap().contains("Imported 2 conversations"));
    assert!(matches!(backup.storage, State::Idle));
}
