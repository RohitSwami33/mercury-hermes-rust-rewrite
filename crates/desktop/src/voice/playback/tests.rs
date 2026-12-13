use super::*;
use crate::interaction_tests::isolated_ui_test;
use std::{cell::RefCell, rc::Rc};

#[derive(Default)]
struct OutputLog {
    playing: bool,
    messages: Vec<String>,
    outputs: Vec<devices::Choice>,
    stops: usize,
    polls: usize,
    failed: bool,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<OutputLog>>);
impl Sink for Fake {
    fn play(&self, body: &str, _: &Preferences, output: &devices::Choice) -> Result<(), String> {
        let mut log = self.0.borrow_mut();
        log.outputs.push(output.clone());
        log.playing = true;
        log.messages.push(body.into());
        Ok(())
    }

    fn busy(&self) -> Result<bool, String> {
        let mut log = self.0.borrow_mut();
        log.polls += 1;
        if log.failed {
            Err("Speaker removed".into())
        } else {
            Ok(log.playing)
        }
    }

    fn stop(&self) {
        let mut log = self.0.borrow_mut();
        if log.playing {
            log.stops += 1;
            log.playing = false;
        }
    }
}

fn fixture() -> (Mercury, Fake) {
    let (mut app, _) = Mercury::new();
    let chat = app
        .library
        .as_ref()
        .unwrap()
        .create_session(None, Some("Voice"))
        .unwrap();
    app.open_chat(chat);
    app.portal_connected = true;
    app.chat.ready = true;
    app.history.turns = vec![mercury_engine::Turn {
        prompt: "First".into(),
        model: "fixture".into(),
        context: String::new(),
        attachments: vec![],
        message_times: vec![],
        entries: vec![mercury_engine::Entry::Assistant {
            continuation: None,
            text: "Completed reply".into(),
            calls: vec![],
        }],
        status: mercury_engine::Status::Complete,
    }];
    app.voice.voices = vec![Voice {
        id: "test".into(),
        name: "Test".into(),
    }];
    app.voice.preferences.auto_read = true;
    let fake = Fake::default();
    app.voice.output = Some(Box::new(fake.clone()));
    (app, fake)
}

#[test]
fn changing_speakers_stops_the_old_sink_and_routes_the_next_message() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        let select = |name: &str| {
            Action::Devices(devices::Change::Output(devices::Choice::Named(name.into())))
        };
        let _ = app.voice_update(select("Laptop"));
        let _ = app.read_finished_reply();
        let epoch = app.voice.speech_epoch;
        let _ = app.voice_update(select("Headset"));
        assert_eq!(fake.0.borrow().stops, 1);
        let _ = app.voice_update(Action::Speak("manual".into(), "Here".into()));
        let _ = app.voice_update(Action::PollSpeech(epoch));
        let log = fake.0.borrow();
        assert_eq!(
            log.outputs,
            [
                devices::Choice::Named("Laptop".into()),
                devices::Choice::Named("Headset".into())
            ]
        );
        assert!(log.playing && log.polls == 0);
    });
}

#[test]
fn switching_auto_read_off_stops_playback_without_disabling_manual_speech() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        let _ = app.read_finished_reply();
        let epoch = app.voice.speech_epoch;
        assert_eq!(fake.0.borrow().messages, ["Completed reply"]);
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert!(app.voice.speaking.is_some());
        app.voice.conversation = true;
        let _ = app.voice_update(Action::AutoRead(false));
        assert_eq!(fake.0.borrow().stops, 1);
        assert!(!fake.0.borrow().playing);
        assert!(app.voice.speaking.is_none());
        assert!(!State::open().preferences.auto_read);
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert_eq!(fake.0.borrow().polls, 1);
        assert!(!app.voice.has_active_input());
        app.voice.conversation = false;
        let _ = app.read_finished_reply();
        let _ = app.voice_update(Action::Speak("favorite".into(), "Explicit".into()));
        let _ = app.voice_update(Action::AutoRead(false));
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert_eq!(fake.0.borrow().messages, ["Completed reply", "Explicit"]);
        assert!(fake.0.borrow().playing);
        assert_eq!(app.voice.speaking.as_deref(), Some("favorite"));
        let _ = app.voice_update(Action::StopSpeaking);
        assert_eq!(fake.0.borrow().stops, 2);
    });
}

#[test]
fn auto_read_off_and_stop_clear_the_queue_without_cancelling_dictation() {
    isolated_ui_test(|| {
        for action in [Action::AutoRead(false), Action::StopSpeaking] {
            let (mut app, fake) = fixture();
            app.voice.finishing = true;
            let input = app.voice.epoch;
            let _ = app.read_finished_reply();
            assert!(app.voice.pending_speech.is_some());
            let _ = app.voice_update(action);
            assert!(app.voice.pending_speech.is_none());
            assert_eq!(app.voice.epoch, input);
            let _ = app.voice_update(Action::Signal(
                input,
                Signal::Transcript("kept words".into(), true),
            ));
            assert_eq!(app.composer.text().trim(), "kept words");
            assert!(fake.0.borrow().messages.is_empty());
        }
    });
}

#[test]
fn an_explicit_request_survives_a_preference_change_and_has_priority_in_the_queue() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.finishing = true;
        let _ = app.voice_update(Action::Speak("manual".into(), "Read this".into()));
        let _ = app.read_finished_reply();
        let _ = app.voice_update(Action::AutoRead(false));
        assert!(app.voice.pending_speech.is_some());
        let _ = app.voice_update(Action::FinishTimeout(app.voice.epoch));
        assert_eq!(fake.0.borrow().messages, ["Read this"]);
    });
}

#[test]
fn a_spoken_interruption_preserves_the_first_words_and_submits_once() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.conversation = true;
        let _ = app.read_finished_reply();
        let old = app.voice.speech_epoch;
        // Simulate the microphone callback arriving before the old playback poll.
        app.voice.recording = true;
        let input = app.voice.epoch;
        let words = |text: &str, done| Action::Signal(input, Signal::Transcript(text.into(), done));
        let _ = app.voice_update(words("Please", false));
        assert_eq!(fake.0.borrow().stops, 1);
        assert!(app.voice.recording);
        assert_eq!(app.voice.transcript, "Please");
        let _ = app.voice_update(Action::PollSpeech(old));
        assert_eq!(app.voice.epoch, input);
        let _ = app.voice_update(words("Please go on", true));
        assert!(app.chat.submitting);
        assert_eq!(app.composer.text().trim(), "Please go on");
        app.chat.submitting = false;
        let _ = app.voice_update(words("Please go on", true));
        let _ = app.voice_update(Action::FinishTimeout(input));
        assert!(!app.chat.submitting && !app.voice.has_active_input());
        assert_eq!(app.composer.text().trim(), "Please go on");
        assert_eq!(fake.0.borrow().messages.len(), 1);
    });
}

#[test]
fn stale_polls_and_deferred_replies_cannot_cross_chat_or_profile_boundaries() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.conversation = true;
        let _ = app.read_finished_reply();
        let poll = app.voice.speech_epoch;
        let new = app
            .library
            .as_ref()
            .unwrap()
            .create_session(None, Some("Other"))
            .unwrap();
        app.open_chat(new);
        let _ = app.voice_update(Action::PollSpeech(poll));
        assert_eq!(fake.0.borrow().stops, 1);
        assert_eq!(fake.0.borrow().polls, 0);
        assert!(!app.voice.conversation && !app.voice.has_active_input());

        app.voice.finishing = true;
        let _ = app.read_reply("reply".into(), "Wrong profile".into());
        assert!(app.voice.pending_speech.is_some());
        app.current
            .as_mut()
            .unwrap()
            .directory
            .push("another-profile");
        let _ = app.voice_update(Action::FinishTimeout(app.voice.epoch));
        assert_eq!(fake.0.borrow().messages, ["Completed reply"]);
        let _ = app.read_reply("current".into(), "Here".into());
        app.current = None;
        let _ = app.voice_update(Action::PollSpeech(app.voice.speech_epoch));
        assert!(app.voice.speaking.is_none());
        assert_eq!(fake.0.borrow().stops, 2);
    });
}

#[test]
fn completed_or_failed_playback_is_retired_only_once() {
    isolated_ui_test(|| {
        for failed in [false, true] {
            let (mut app, fake) = fixture();
            let _ = app.read_finished_reply();
            let epoch = app.voice.speech_epoch;
            fake.0.borrow_mut().failed = failed;
            fake.0.borrow_mut().playing = false;
            let _ = app.voice_update(Action::PollSpeech(epoch));
            assert!(app.voice.speaking.is_none() && app.voice.speech_owner.is_none());
            assert_eq!(app.voice.error.is_some(), failed);
            let _ = app.voice_update(Action::PollSpeech(epoch));
            assert_eq!(fake.0.borrow().polls, 1);
        }
    });
}
