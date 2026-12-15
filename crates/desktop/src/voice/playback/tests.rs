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
    speech: Option<(String, f32)>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<OutputLog>>);
impl Sink for Fake {
    fn play(&self, body: &str, voice_id: &str, speed: f32, output: &devices::Choice) -> Result<(), String> {
        let mut log = self.0.borrow_mut();
        if log.failed {
            return Err("Speaker unavailable".into());
        }
        log.outputs.push(output.clone());
        log.playing = true;
        log.messages.push(body.into());
        log.speech = Some((voice_id.into(), speed));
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
        locale: String::new(),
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
        app.voice.conversation = true;
        let _ = app.read_finished_reply();
        let epoch = app.voice.speech_epoch;
        let _ = app.voice_update(select("Headset"));
        assert_eq!(fake.0.borrow().stops, 1);
        assert!(!app.voice.conversation && !app.voice.has_active_input());
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert!(!app.voice.conversation && !app.voice.has_active_input());
        assert_eq!(fake.0.borrow().polls, 0);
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
fn automatic_playback_uses_the_locale_voice_and_configured_speed() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.voices[0].locale = "zh-TW".into();
        app.voice.preferences.locale = "zh-TW".into();
        app.voice.preferences.speed = 1.5;
        let _ = app.read_finished_reply();
        assert_eq!(fake.0.borrow().speech, Some(("test".into(), 1.5)));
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
            app.voice.conversation = failed;
            let _ = app.read_finished_reply();
            let epoch = app.voice.speech_epoch;
            fake.0.borrow_mut().failed = failed;
            fake.0.borrow_mut().playing = false;
            let _ = app.voice_update(Action::PollSpeech(epoch));
            assert!(app.voice.speaking.is_none() && app.voice.speech_owner.is_none());
            assert_eq!(app.voice.error.is_some(), failed);
            assert!(!app.voice.conversation && !app.voice.has_active_input());
            let _ = app.voice_update(Action::PollSpeech(epoch));
            assert_eq!(fake.0.borrow().polls, 1);
            assert!(!app.voice.conversation && !app.voice.has_active_input());
        }
        let (mut app, fake) = fixture();
        app.voice.conversation = true;
        fake.0.borrow_mut().failed = true;
        let _ = app.read_finished_reply();
        assert_eq!(app.voice.error.as_deref(), Some("Speaker unavailable"));
        assert!(!app.voice.conversation && !app.voice.has_active_input());
        assert!(app.voice.speaking.is_none());
    });
}

#[test]
fn playback_only_defers_or_restarts_for_the_matching_input_state() {
    isolated_ui_test(|| {
        let (mut app, _) = fixture();
        let voice = &mut app.voice;
        assert!(!voice.defer_automatic_reply());
        voice.finishing = true;
        assert!(voice.defer_automatic_reply());
        voice.preferences.auto_read = false;
        assert!(!voice.defer_automatic_reply());
        voice.preferences.auto_read = true;
        voice.voices.clear();
        assert!(!voice.defer_automatic_reply());
        voice.voices.push(Voice {
            id: "test".into(),
            name: "Test".into(),
            locale: String::new(),
        });
        voice.conversation = true;
        assert!(!voice.defer_automatic_reply());
        assert!(!voice.resume_after_speech(false));
        voice.finishing = false;
        assert!(voice.resume_after_speech(false));
        assert!(!voice.resume_after_speech(true));
        voice.authorizing = true;
        assert!(!voice.resume_after_speech(false));
        voice.authorizing = false;
        voice.conversation = false;
        assert!(!voice.resume_after_speech(false));
    });
}

#[test]
fn automatic_playback_yields_to_authorization_recording_and_manual_speech() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.authorizing = true;
        let _ = app.read_reply("reply".into(), "answer".into());
        assert!(app.voice.authorizing && !fake.0.borrow().playing);
        let _ = app.voice_update(Action::Speak("manual".into(), "chosen".into()));
        assert!(!app.voice.authorizing && fake.0.borrow().playing);
        let _ = app.voice_update(Action::StopSpeaking);
        app.voice.recording = true;
        let _ = app.read_reply("during".into(), "reply".into());
        assert!(app.voice.recording && app.voice.pending_speech.is_none());
        app.voice.recording = false;
        app.voice.finishing = true;
        let _ = app.voice_update(Action::Speak("chosen".into(), "keep".into()));
        let _ = app.read_reply("later".into(), "auto".into());
        assert_eq!(app.voice.pending_speech.as_ref().unwrap().id, "chosen");
    });
}

#[test]
fn partial_transcripts_interrupt_replies_only_in_a_live_conversation() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        let _ = app.read_finished_reply();
        let epoch = app.voice.epoch;
        let words = |s: &str| Action::Signal(epoch, Signal::Transcript(s.into(), false));
        let _ = app.voice_update(words("manual note"));
        assert!(fake.0.borrow().playing);
        app.voice.conversation = true;
        let _ = app.voice_update(words("  "));
        assert!(fake.0.borrow().playing);
        let _ = app.voice_update(words("continue"));
        assert!(!fake.0.borrow().playing);
        let current = app.voice.speech_epoch;
        let _ = app.voice_update(Action::PollSpeech(current));
        assert_eq!(fake.0.borrow().polls, 0);
        assert_eq!(app.voice.speech_epoch, current);
    });
}

#[test]
fn disconnect_removes_the_gateway_from_the_reusable_pool() {
    isolated_ui_test(|| {
        use crate::remote::{Connection, Route};
        let (mut app, _) = fixture();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let connection = Connection::new(root, Route::Local, Default::default());
        app.gateway_pool.insert(Route::Local, connection);
        app.disconnect_gateway(&Route::Local).unwrap();
        assert!(!app.gateway_pool.contains_key(&Route::Local));
    });
}

#[test]
fn disabling_a_spoken_reply_ends_the_conversation_before_a_late_poll() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.conversation = true;
        let _ = app.read_finished_reply();
        let epoch = app.voice.speech_epoch;
        assert!(fake.0.borrow().playing);
        let _ = app.voice_update(Action::AutoRead(true));
        assert!(app.voice.conversation && fake.0.borrow().playing);
        let _ = app.voice_update(Action::AutoRead(false));
        assert!(!app.voice.conversation && app.voice.speaking.is_none());
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert!(!app.voice.has_active_input());
        let _ = app.voice_update(Action::Conversation(false));
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert!(!app.voice.conversation && !app.voice.has_active_input());
        app.voice.conversation = true;
        app.voice.recording = true;
        let _ = app.voice_update(Action::AutoRead(false));
        assert!(app.voice.conversation && app.voice.recording);
    });
}

#[test]
fn a_voice_conversation_starts_only_when_a_speech_output_exists() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.voices.clear();
        app.voice.dictation_check = || panic!("missing output must stop before recording");
        let reason = app.voice.speech_unavailable().expect("no installed voice is a reason");
        app.voice.conversation = true;
        let _ = app.voice_update(Action::Conversation(true));
        assert!(!app.voice.conversation, "a conversation that cannot speak has no next step");
        assert!(!app.voice.recording, "the microphone is not opened for a conversation that cannot speak");
        assert_eq!(app.voice.error.as_deref(), Some(reason));

        app.voice.voices.push(Voice { id: "test".into(), name: "Test".into(), locale: String::new() });
        app.voice.error = None;
        assert!(app.voice.begin_conversation());
        assert!(app.voice.conversation && app.voice.error.is_none());
        assert!(fake.0.borrow().messages.is_empty());
    });
}

// The silent recorder exercises the local capture path. macOS uses system authorization.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_spoken_conversation_speaks_and_resumes_once_with_automatic_reading_off() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.preferences.auto_read = false;
        app.voice.microphone = recorder::SILENT_MICROPHONE;
        app.voice.dictation_check = || None;
        let _ = app.voice_update(Action::Conversation(true));
        assert!(app.voice.conversation && app.voice.recording);
        let _ = app.voice_update(Action::CancelRecord);
        let _ = app.read_finished_reply();
        assert_eq!(fake.0.borrow().messages, ["Completed reply"], "a conversation speaks even when automatic reading is off");
        let epoch = app.voice.speech_epoch;
        fake.0.borrow_mut().playing = true;
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert!(app.voice.speaking.is_some() && !app.voice.recording);
        fake.0.borrow_mut().playing = false;
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert!(app.voice.recording, "a finished reply reopens the microphone once");
        let polls = fake.0.borrow().polls;
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert_eq!(fake.0.borrow().polls, polls, "the same poll cannot listen twice");
        let _ = app.voice_update(Action::CancelRecord);
    });
}

#[test]
fn a_stale_playback_poll_cannot_listen_after_the_conversation_stops() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.conversation = true;
        app.voice.dictation_check = || panic!("a stale poll must not try to record");
        let _ = app.read_finished_reply();
        let epoch = app.voice.speech_epoch;
        assert!(app.voice.speaking.is_some());
        let _ = app.voice_update(Action::Conversation(false));
        assert!(!app.voice.conversation && app.voice.speaking.is_none());
        let polls = fake.0.borrow().polls;
        fake.0.borrow_mut().playing = false;
        let _ = app.voice_update(Action::PollSpeech(epoch));
        assert!(!app.voice.recording, "a poll from the stopped utterance must not listen again");
        assert_eq!(fake.0.borrow().polls, polls);
    });
}

#[test]
fn a_missing_speech_output_never_falls_back_to_another_voice() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.voices.clear();
        app.voice.conversation = true;
        let _ = app.read_reply("reply".into(), "answer".into());
        assert!(!app.voice.conversation, "a reply that cannot be spoken ends the conversation");
        assert!(app.voice.speaking.is_none());
        assert!(fake.0.borrow().messages.is_empty(), "no other speech path is tried");
        assert!(app.voice.error.is_some());
    });
}

#[test]
fn a_conversation_that_lost_its_speech_output_ends_with_a_reason() {
    isolated_ui_test(|| {
        let (mut app, fake) = fixture();
        app.voice.conversation = true;
        app.voice.voices.clear();
        let reason = app.voice.speech_unavailable().unwrap();
        let _ = app.read_finished_reply();
        assert!(!app.voice.conversation);
        assert_eq!(app.voice.error.as_deref(), Some(reason));
        assert!(fake.0.borrow().messages.is_empty());

        app.voice.error = None;
        app.voice.end_unspoken_conversation();
        assert!(app.voice.error.is_none(), "an idle voice state is untouched");
        app.voice.voices.push(Voice { id: "test".into(), name: "Test".into(), locale: String::new() });
        app.voice.conversation = true;
        app.voice.end_unspoken_conversation();
        assert!(app.voice.conversation && app.voice.error.is_none(), "a conversation that can speak stays on");
    });
}
