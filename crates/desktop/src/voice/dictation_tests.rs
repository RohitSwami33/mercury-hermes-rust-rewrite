use super::*;

#[test]
fn wake_respects_drafts_at_activation_and_when_recognition_finishes() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let directory = tempfile::tempdir().unwrap();
        let file = mercury_engine::Attachment::capture_bytes(
            directory.path(), "notes.txt".into(), b"draft fixture",
        ).unwrap();
        for (draft, attached, pending) in [("私人草稿", false, 0), ("", true, 0), ("", false, 1)] {
            app.composer = iced::widget::text_editor::Content::new();
            app.draft_files.files.clear();
            app.draft_files.pending = 0;
            assert!(matches!(app.wake_action(), Action::Conversation(true)));
            app.composer = iced::widget::text_editor::Content::with_text(draft);
            if attached { app.draft_files.files.push(file.clone()); }
            app.draft_files.pending = pending;
            assert!(matches!(app.wake_action(), Action::Record));
            assert_eq!(app.composer.cursor().position.column, draft.len());
            app.voice.conversation = true;
            app.voice.transcript = "打开笔记".into();
            let _ = app.finish_voice_turn();
            assert_eq!(app.composer.text(), format!("{draft}打开笔记"));
            assert_eq!(app.draft_files.files.len(), usize::from(attached));
            assert_eq!(app.draft_files.pending, pending);
            assert!(!app.voice.conversation && !app.running);
        }
    });
}

#[test]
fn dictation_spaces_at_the_caret_or_start_of_the_selection() {
    use iced::widget::text_editor::{Content, Cursor, Position};
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        for (draft, column, selection, spoken, expected) in [
            ("Hello there ", 5, None, "world", "Hello world there "),
            ("你好，OK", 6, None, "水星", "你好水星，OK"),
            ("你好abc，OK", 9, Some(6), "水星", "你好水星，OK"),
            ("你好abc，OK", 6, Some(9), "水星", "你好水星，OK"),
            (" end", 0, None, "start ", "start end"),
        ] {
            app.composer = Content::with_text(&format!("first\n{draft}"));
            let pos = |column| Position { line: 1, column };
            app.composer.move_to(Cursor { position: pos(column), selection: selection.map(pos) });
            app.voice.transcript = spoken.into();
            app.finish_dictation();
            assert_eq!(app.composer.text(), format!("first\n{expected}"));
        }
    });
}

#[test]
fn read_aloud_waits_for_stopped_dictation_to_reach_its_draft() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = app
            .library
            .as_ref()
            .unwrap()
            .create_session(None, Some("Dictation"))
            .unwrap();
        app.current = Some(chat.clone());
        app.voice.voices = vec![Voice {
            id: "v".into(),
            name: "Fixture".into(),
            locale: String::new(),
        }];
        app.voice.recording = true;
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::StopRecord);
        // Empty text exercises speech validation without playing audio.
        let _ = app.voice_update(Action::Speak("0:0".into(), String::new()));
        assert!(app.voice.finishing);
        assert_eq!(
            app.voice.epoch, epoch,
            "read-aloud must keep the pending transcript valid"
        );
        assert!(
            app.voice.error.is_none(),
            "speech output must wait for the dictated words"
        );
        assert!(app.composer.text().trim().is_empty());

        let _ = app.voice_update(Action::Signal(
            epoch,
            Signal::Transcript("words that arrived later".into(), true),
        ));
        assert_eq!(app.composer.text().trim(), "words that arrived later");
        assert_eq!(
            std::fs::read_to_string(chat.directory.join("draft.txt"))
                .unwrap()
                .trim(),
            "words that arrived later"
        );
        assert!(!app.voice.finishing && !app.voice.recording);
        assert_eq!(
            app.voice.error.as_deref(),
            Some("This message has no text to read."),
            "read-aloud resumes after the draft is saved"
        );
    });
}
#[test]
fn changing_chat_or_cancelling_dictation_drops_the_deferred_read_aloud() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap();
        let first = library.create_session(None, Some("First")).unwrap();
        let second = library.create_session(None, Some("Second")).unwrap();
        app.current = Some(first);
        app.voice.voices = vec![Voice {
            id: "v".into(),
            name: "Fixture".into(),
            locale: String::new(),
        }];
        for switch_chat in [true, false] {
            app.voice.recording = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::StopRecord);
            let _ = app.voice_update(Action::Speak("0:0".into(), String::new()));
            if switch_chat {
                app.open_chat(second.clone());
                assert_eq!(app.current.as_ref().unwrap().id, second.id);
            } else {
                let _ = app.voice_update(Action::CancelRecord);
            }
            let _ = app.voice_update(Action::Signal(
                epoch,
                Signal::Transcript("discarded words".into(), true),
            ));
            assert!(app.composer.text().trim().is_empty());
            assert!(app.voice.error.is_none());

            // A later recording must not replay the cancelled read-aloud request.
            app.voice.recording = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(
                epoch,
                Signal::Transcript("new words".into(), true),
            ));
            assert_eq!(app.composer.text().trim(), "new words");
            assert!(app.voice.error.is_none());
            app.composer = iced::widget::text_editor::Content::new();
        }
    });
}
#[test]
fn a_gateway_scope_change_cannot_receive_a_deferred_dictation_transcript() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = app
            .library
            .as_ref()
            .unwrap()
            .create_session(None, Some("Previous scope"))
            .unwrap();
        app.current = Some(chat);
        app.voice.voices = vec![Voice {
            id: "v".into(),
            name: "Fixture".into(),
            locale: String::new(),
        }];
        app.voice.recording = true;
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::StopRecord);
        let _ = app.voice_update(Action::Speak("0:0".into(), String::new()));
        app.chat.scopes_available = true;
        app.chat.scope = Some("previous-project".into());
        let _ = app.select_gateway_scope(None);
        assert!(app.current.is_none());
        let _ = app.voice_update(Action::Signal(
            epoch,
            Signal::Transcript("previous scope's words".into(), true),
        ));
        assert!(app.composer.text().trim().is_empty());
        assert!(app.voice.error.is_none());
        assert!(!app.voice.finishing && !app.voice.recording);
    });
}
#[test]
fn failed_dictation_keeps_its_error_and_drops_the_deferred_read_aloud() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.voice.voices = vec![Voice {
            id: "v".into(),
            name: "Fixture".into(),
            locale: String::new(),
        }];
        app.voice.recording = true;
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::StopRecord);
        let _ = app.voice_update(Action::Speak("0:0".into(), String::new()));
        let _ = app.voice_update(Action::Signal(
            epoch,
            Signal::Failure("Recognition failed".into()),
        ));
        assert_eq!(app.voice.error.as_deref(), Some("Recognition failed"));
        assert!(!app.voice.finishing && !app.voice.recording);
        app.voice.error = None;
        app.voice.recording = true;
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::Signal(
            epoch,
            Signal::Transcript("try again".into(), true),
        ));
        assert_eq!(app.composer.text().trim(), "try again");
        assert!(app.voice.error.is_none());
    });
}

#[test]
fn a_take_the_microphone_cut_short_is_offered_in_the_draft_and_never_sent() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = app
            .library
            .as_ref()
            .unwrap()
            .create_session(None, Some("Dictation"))
            .unwrap();
        app.current = Some(chat.clone());
        app.voice.preferences.wake_word = false;
        let interrupted = |text: &str| Signal::Interrupted(text.into(), "The microphone stopped".into());

        // A take from an earlier recording is stale.
        app.voice.recording = true;
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::Signal(epoch.wrapping_sub(1), interrupted("stale words")));
        assert!(app.composer.text().trim().is_empty());
        assert!(app.voice.recording && app.voice.error.is_none());

        // The device ends first, even in a voice conversation that would send a finished turn.
        app.voice.conversation = true;
        let _ = app.voice_update(Action::Signal(epoch, interrupted("words before the cable came out")));
        assert_eq!(app.composer.text().trim(), "words before the cable came out");
        assert_eq!(
            std::fs::read_to_string(chat.directory.join("draft.txt")).unwrap().trim(),
            "words before the cable came out"
        );
        assert_eq!(app.voice.error.as_deref(), Some("The microphone stopped"));
        assert!(!app.voice.recording && !app.voice.finishing && !app.running);
        assert_ne!(app.voice.epoch, epoch, "the interrupted take is settled");
        app.voice.conversation = false;

        // The same take arriving again, or racing a Stop, adds nothing.
        let _ = app.voice_update(Action::Signal(epoch, interrupted("words before the cable came out")));
        assert_eq!(app.composer.text().trim(), "words before the cable came out");

        // A take the device ended and the recognizer then failed on arrives as the device
        // failure, so wake listening is switched off instead of reopening the failed input.
        app.voice.error = None;
        app.voice.preferences.wake_word = true;
        app.voice.recording = true;
        let epoch = app.voice.epoch;
        let both = "The microphone stopped The local speech model is unavailable";
        let _ = app.voice_update(Action::Signal(epoch, Signal::InputFailure(both.into())));
        assert!(!app.voice.preferences.wake_word && !app.voice.wake_listening && !app.voice.recording);
        assert!(app.voice.wake_failure.as_deref().is_some_and(|shown| shown.contains(both)), "both causes are shown");
        assert_eq!(app.composer.text().trim(), "words before the cable came out", "the draft is kept and not sent");
        assert!(!app.running);
        app.voice.wake_failure = None;

        // Wake audio is never a draft.
        app.composer = iced::widget::text_editor::Content::new();
        app.voice.error = None;
        app.voice.wake_listening = true;
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::Signal(epoch, interrupted("Hey Mercury send it")));
        assert!(app.composer.text().trim().is_empty());
        assert!(!app.voice.wake_listening && app.voice.transcript.is_empty());
    });
}
