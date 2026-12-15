use super::*;
use crate::interaction_tests::isolated_ui_test;

fn named(name: &str) -> Choice {
    Choice::Named(name.into())
}

#[test]
fn choices_persist_per_machine_and_independent_windows_keep_the_other_route() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("devices.json");
    let open = || Devices::load(Some(file.clone()));
    let mut first = open();
    let mut second = open();
    assert_eq!(first.input(), Ok(&Choice::Default));
    assert_eq!(first.output(), Ok(&Choice::Default));
    first.save(Change::Input(named("Headset"))).unwrap();
    second.save(Change::Output(named("Laptop"))).unwrap();
    let current = open();
    assert_eq!(current.input(), Ok(&named("Headset")));
    assert_eq!(current.output(), Ok(&named("Laptop")));
    first.save(Change::Input(Choice::Default)).unwrap();
    assert_eq!(open().input(), Ok(&Choice::Default));
    assert_eq!(open().output(), Ok(&named("Laptop")));
    assert_eq!(
        Devices::load(Some(root.path().join("other.json"))).routes,
        Routes::default()
    );
    assert!(second.save(Change::Output(named(""))).is_err());
    assert_eq!(open().output(), Ok(&named("Laptop")));
    assert!(
        serde_json::to_value(Preferences::default())
            .unwrap()
            .get("input")
            .is_none()
    );
}

#[test]
fn unreadable_routes_require_an_explicit_reset() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("devices.json");
    for bad in [
        "not a settings file",
        "{}",
        r#"{"input":{"Named":""},"output":"Default"}"#,
    ] {
        std::fs::write(&path, bad).unwrap();
        let mut devices = Devices::load(Some(path.clone()));
        assert_eq!(devices.input(), Err(RESET));
        assert_eq!(devices.output(), Err(RESET));
        assert!(devices.save(Change::Input(Choice::Default)).is_err());
        devices.save(Change::Reset).unwrap();
        assert!(!Devices::load(Some(path.clone())).invalid);
        assert_eq!(devices.input(), Ok(&Choice::Default));
    }
}

#[test]
fn removal_or_a_duplicate_name_never_opens_another_device() {
    let available = || Ok(vec![("Laptop".into(), 1), ("Headset".into(), 2)]);
    for kind in ["microphone", "speaker"] {
        let choice = named("Headset");
        assert_eq!(choice.resolve(kind, || panic!(), available).unwrap(), 2);
        assert_eq!(
            Choice::Default
                .resolve(kind, || Some(3), || panic!())
                .unwrap(),
            3
        );
        let result = choice.resolve(kind, || panic!(), || Ok(vec![("Laptop".into(), 1)]));
        assert!(result.unwrap_err().contains("missing"));
        let result = choice.resolve(
            kind,
            || panic!(),
            || Ok(vec![("Headset".into(), 1), ("Headset".into(), 2)]),
        );
        assert!(result.unwrap_err().contains("ambiguous"));
        assert!(
            choice
                .resolve::<u8>(kind, || panic!(), || Err("disconnected".into()))
                .is_err()
        );
        assert_eq!(
            named("Laptop")
                .resolve(kind, || panic!(), available)
                .unwrap(),
            1
        );
    }
    assert_eq!(
        options(&[
            "Headset".into(),
            "".into(),
            "Headset".into(),
            "Laptop".into()
        ]),
        [Choice::Default, named("Headset"), named("Laptop")]
    );
}

#[test]
fn a_lost_input_interrupts_manual_recording_only_for_the_current_stream() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.voice.recording = true;
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::CheckInputStream(epoch.wrapping_sub(1)));
        assert!(app.voice.recording);
        let _ = app.voice_update(Action::CheckInputStream(epoch));
        assert!(!app.voice.recording);
        assert!(app.voice.error.as_deref().unwrap().contains("disconnected"));
        let _ = app.voice_update(Action::Signal(
            epoch,
            Signal::Transcript("stale".into(), true),
        ));
        assert!(app.composer.text().trim().is_empty());
    });
}

#[test]
fn changing_input_retires_wake_callbacks_and_late_results_cannot_select_a_device() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let change = |c| Action::Devices(c);
        let _ = app.voice_update(change(Change::Input(named("Laptop"))));
        app.voice.wake_listening = true;
        app.voice.preferences.wake_word = true;
        let old = app.voice.epoch;
        let _ = app.voice_update(Action::Signal(
            old,
            Signal::InputOpened("Laptop".into(), 44100),
        ));
        assert_eq!(
            app.voice.devices.active_input.as_deref(),
            Some("Laptop · 44100 Hz")
        );
        let _ = app.voice_update(change(Change::Input(named("Headset"))));
        assert!(!app.voice.wake_listening && !app.voice.preferences.wake_word);
        assert!(app.voice.devices.active_input.is_none());
        assert_ne!(old, app.voice.epoch);
        assert_eq!(State::open().devices.input(), Ok(&named("Headset")));
        app.voice.recording = true;
        let new = app.voice.epoch;
        let _ = app.voice_update(Action::Signal(
            new,
            Signal::InputOpened("Headset".into(), 48000),
        ));
        for event in [
            Signal::InputOpened("Laptop".into(), 44100),
            Signal::Transcript("old words".into(), true),
            Signal::InputFailure("removed".into()),
        ] {
            let _ = app.voice_update(Action::Signal(old, event));
        }
        assert_eq!(
            app.voice.devices.active_input.as_deref(),
            Some("Headset · 48000 Hz")
        );
        assert!(app.voice.recording);
        assert!(app.composer.text().trim().is_empty());
        let _ = app.voice_update(change(Change::Output(named("Speaker"))));
        assert_eq!(app.voice.epoch, new);
        assert!(app.voice.recording);
        let _ = app.voice_update(Action::Signal(new, Signal::InputFailure("removed".into())));
        assert!(!app.voice.recording);
        assert_eq!(app.voice.error.as_deref(), Some("removed"));
        let _ = app.voice_update(change(Change::Input(Choice::Default)));
        assert_eq!(State::open().devices.input(), Ok(&Choice::Default));
        let _ = app.voice_update(change(Change::Refresh));
        let stale = app.voice.devices.refresh;
        let _ = app.voice_update(change(Change::Refresh));
        let current = app.voice.devices.refresh;
        let _ = app.voice_update(change(Change::Found(stale, Err("stale".into()))));
        assert!(app.voice.devices.scanning && app.voice.error.is_none());
        let _ = app.voice_update(change(Change::Found(current, Ok(Inventory::default()))));
        assert!(!app.voice.devices.scanning);
        assert!(app.voice.devices.inventory.is_some());
    });
}

#[test]
fn selections_distinguish_default_routes_from_named_devices_and_scan_errors() {
    assert_eq!(Choice::Default.to_string(), "System default");
    assert_eq!(named("Mic").to_string(), "Device · Mic");
    assert!(Choice::Default.require_system_output().is_ok());
    assert!(named("Mic").require_system_output().is_err());
    let err = cpal::DevicesError::BackendSpecific {
        err: cpal::BackendSpecificError {
            description: "offline".into(),
        },
    };
    assert!(endpoints(Err::<std::iter::Empty<cpal::Device>, _>(err)).is_err());
    assert!(endpoints(Ok(std::iter::empty())).unwrap().is_empty());
}

#[test]
fn routes_accept_the_exact_size_limit_and_reject_invalid_paths_and_links() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("devices.json");
    let mut json = serde_json::to_vec(&Routes::default()).unwrap();
    json.resize(8192, b' ');
    std::fs::write(&file, &json).unwrap();
    assert!(!Devices::load(Some(file.clone())).invalid);
    #[cfg(unix)]
    {
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(Devices::load(Some(link)).invalid);
    }
    json.push(b' ');
    std::fs::write(&file, &json).unwrap();
    assert!(Devices::load(Some(file)).invalid);
    assert!(Devices::load(Some(root.path().join("bad\0path"))).invalid);
}

#[test]
fn only_manual_dictation_preserves_words_and_only_active_inputs_are_displayed() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let epoch = app.voice.epoch;
        let opened = || Action::Signal(epoch, Signal::InputOpened("Mic".into(), 48000));
        let _ = app.voice_update(opened());
        assert!(app.voice.devices.active_input.is_none());
        app.voice.recording = true;
        assert!(!app.voice.preserve_dictation());
        app.voice.transcript = "keep".into();
        assert!(app.voice.preserve_dictation());
        app.voice.wake_listening = true;
        assert!(!app.voice.preserve_dictation());
        for (recording, wake) in [(true, false), (false, true)] {
            app.voice.recording = recording;
            app.voice.wake_listening = wake;
            app.voice.devices.active_input = None;
            let _ = app.voice_update(opened());
            let labels = crate::interaction_tests::element_texts(view(&app));
            assert!(labels.iter().any(|text| text.contains("Listening · Mic")));
        }
        app.voice.wake_listening = false;
        assert!(!app.voice.preserve_dictation());
        assert!(
            !crate::interaction_tests::element_texts(view(&app))
                .iter()
                .any(|text| text.contains("Listening · Mic"))
        );
    });
}

#[test]
fn switching_or_resetting_routes_keeps_the_final_manual_result_once() {
    isolated_ui_test(|| {
        for change in [Change::Input(named("New input")), Change::Reset] {
            let (mut app, _) = Mercury::new();
            let _ = app.voice_update(Action::Devices(Change::Input(named("Old input"))));
            app.voice.recording = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::StopRecord);
            let _ = app.voice_update(Action::Devices(change));
            assert!(app.voice.finishing);
            assert_eq!(app.voice.epoch, epoch);
            for text in ["finished dictation", "stale"] {
                let _ =
                    app.voice_update(Action::Signal(epoch, Signal::Transcript(text.into(), true)));
            }
            let _ = app.voice_update(Action::FinishTimeout(epoch));
            assert_eq!(app.composer.text().trim(), "finished dictation");
            assert!(!app.voice.finishing);
        }
    });
}

#[test]
fn changing_inputs_never_preserves_cancelled_wake_or_conversation_results() {
    isolated_ui_test(|| {
        for (wake, conversation) in [(false, false), (true, false), (false, true)] {
            let (mut app, _) = Mercury::new();
            app.voice.finishing = true;
            app.voice.wake_listening = wake;
            app.voice.conversation = conversation;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Devices(Change::Reset));
            if !wake && !conversation {
                let _ = app.voice_update(Action::CancelRecord);
            }
            let _ = app.voice_update(Action::Signal(
                epoch,
                Signal::Transcript("stale".into(), true),
            ));
            assert!(app.composer.text().trim().is_empty());
        }
    });
}
