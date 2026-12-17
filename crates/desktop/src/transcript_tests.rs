use super::*;
use crate::interaction_tests::{element_texts, isolated_ui_test};
use serde_json::json;

fn conversation(count: usize) -> History {
    let mut history = History::default();
    history.turns = (0..count)
        .map(|index| mercury_engine::Turn {
            prompt: format!("Question {index}"),
            entries: vec![Entry::Assistant {
                text: format!(
                    "**Answer {index}**\n\n{}",
                    "A paragraph with a `code` sample.\n\n".repeat(4)
                ),
                calls: vec![],
                continuation: None,
            }],
            attachments: vec![],
            message_times: vec![],
            context: String::new(),
            model: "fixture".into(),
            status: Status::Complete,
        })
        .collect();
    history
}

#[test]
fn opening_a_long_chat_only_lays_out_recent_turns() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let history = conversation(500);
        let wire = json!({"native_history": history});
        let started = std::time::Instant::now();
        let _ = app.gateway_update(remote::Update::snapshot(wire));
        let accepted = started.elapsed();
        let visible = element_texts(app.transcript(false));
        let questions = visible
            .iter()
            .filter(|label| label.starts_with("Question "))
            .count();
        eprintln!(
            "Decode and apply {accepted:?}, with first layout {:?}, {questions} mounted",
            started.elapsed()
        );
        assert_eq!(app.history, history);
        assert!(visible.iter().any(|text| text == "Question 499"));
        assert_eq!(questions, 8);
        assert_eq!(app.rendered.len(), 8);
        assert!(!visible.iter().any(|text| text == "Question 491"));
        assert!(visible.iter().any(|text| text == "Show earlier messages"));
    });
}

fn first_span(app: &Mercury, row: usize, entry: usize) -> String {
    let content = app.rendered[row][entry].as_ref().unwrap();
    let markdown::Item::Paragraph(text) = &content.items()[0] else {
        panic!("missing reply")
    };
    text.spans(Theme::Light.into())[0].text.to_string()
}

#[test]
fn paging_preserves_absolute_turns_and_discarded_pages_can_be_revisited() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let original = conversation(25);
        app.accept_snapshot(original.clone());
        let epoch = app.run_id;
        let messages =
            crate::interaction_tests::click_label(app.transcript(true), "Show earlier messages");
        assert_eq!(messages.len(), 1);
        let _ = app.update(messages.into_iter().next().unwrap());
        assert_eq!(app.visible_turns(), 9..25);
        assert_eq!(app.chat_anchor.unwrap().turn, 16);
        assert!(!app.follow_stream);
        assert_eq!(first_span(&app, 0, 0), "Answer 9");
        assert_eq!(first_span(&app, 15, 0), "Answer 24");

        let _ = app.update(Message::HistoryPage(epoch, Direction::Earlier));
        assert_eq!(app.visible_turns(), 1..17);
        assert_eq!(first_span(&app, 15, 0), "Answer 16");
        let _ = app.update(Message::HistoryPage(epoch, Direction::Earlier));
        assert_eq!(app.visible_turns(), 0..9);
        assert_eq!(app.chat_anchor.unwrap().turn, 0);
        let _ = app.update(Message::HistoryPage(epoch, Direction::Earlier));
        assert_eq!(app.visible_turns(), 0..9);

        let _ = app.update(Message::HistoryPage(epoch, Direction::Newer));
        assert_eq!(app.visible_turns(), 1..17);
        assert_eq!(app.chat_anchor.unwrap().turn, 9);
        let _ = app.update(Message::HistoryPage(epoch, Direction::Newer));
        assert_eq!(app.visible_turns(), 9..25);
        assert_eq!(app.chat_anchor.unwrap().turn, 17);
        let _ = app.update(Message::HistoryPage(epoch, Direction::Newer));
        assert_eq!(app.visible_turns(), 9..25);
        assert_eq!(app.history, original);

        let _ = app.update(Message::HistoryPage(epoch, Direction::Latest));
        assert!(app.follow_stream && app.chat_anchor.is_none());
        assert_eq!(app.visible_turns(), 17..25);
        let _ = app.update(Message::HistoryPage(
            epoch.wrapping_add(1),
            Direction::Earlier,
        ));
        assert_eq!(
            app.visible_turns(),
            17..25,
            "stale click from a different chat"
        );
    });
}

#[test]
fn streaming_while_reading_older_turns_never_writes_into_the_last_visible_reply() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let mut history = conversation(32);
        history.turns[31].status = Status::Running;
        app.accept_snapshot(history);
        for _ in 0..2 {
            let _ = app.show_page(app.run_id, Direction::Earlier);
        }
        assert_eq!(app.visible_turns(), 8..24);
        let _ = app.update(Message::FinishChatScrollRestore(app.scroll_restore_epoch));
        let _ = app.scrolled(false, true, Default::default());
        assert!(
            !app.follow_stream,
            "the bottom of a historical page is not live"
        );
        let mut refreshed = app.history.clone();
        refreshed.turns[8].entries = vec![Entry::Assistant {
            text: "Edited".into(),
            calls: vec![],
            continuation: None,
        }];
        app.accept_snapshot(refreshed);
        assert_eq!(app.visible_turns(), 8..24);
        assert_eq!(first_span(&app, 0, 0), "Edited");
        for (kind, text) in [
            ("message.correction", "redirect"),
            ("reasoning.delta", "step"),
            ("message.delta", "reply"),
        ] {
            let _ = app.gateway_update(remote::Update::Event(
                json!({"type":kind,"payload":{"text":text}}),
            ));
        }
        assert_eq!(app.rendered[15].len(), 1);
        assert_eq!(first_span(&app, 15, 0), "Answer 23");
        assert_eq!(app.chat.thinking[&(31, 2)], "step");
        let _ = app.follow_submission();
        assert!(app.follow_stream);
        assert_eq!(app.visible_turns(), 24..32);
        assert_eq!(first_span(&app, 7, 2), "reply");
        let _ = app.gateway_update(remote::Update::Deltas(vec![
            json!({"payload":{"text":"!"}}),
        ]));
        assert_eq!(first_span(&app, 7, 2), "reply!");
        app.accept_snapshot(app.history.clone());
        assert_eq!(first_span(&app, 7, 2), "reply!");

        let _ = app.show_page(app.run_id, Direction::Earlier);
        app.accept_snapshot(conversation(2));
        assert_eq!(app.visible_turns(), 0..2);
        assert_eq!(first_span(&app, 1, 0), "Answer 1");
        assert!(app.follow_stream && app.chat_anchor.is_none());
        app.accept_snapshot(History::default());
        assert!(app.rendered.is_empty() && app.visible_turns().is_empty());
    });
}

#[test]
fn oversized_turns_remain_whole_and_each_page_makes_progress() {
    let mut history = conversation(4);
    history.turns[1].entries = vec![Entry::User { text: "a".into() }; 65];
    history.turns[2].entries = vec![Entry::Tool {
        id: "t".into(),
        name: "read".into(),
        approved: true,
        result: "界".repeat(9_000),
        content: None,
    }];
    let mut page = chat_scroll::latest(&history.turns);
    assert_eq!(page, 3..4);
    for expected in [2..4, 1..3, 0..2] {
        let (next, turn) = chat_scroll::adjacent(&history.turns, page, Direction::Earlier).unwrap();
        assert_eq!(next, expected);
        assert_eq!(turn, expected.start);
        page = next;
    }
    assert!(chat_scroll::adjacent(&history.turns, page, Direction::Earlier).is_none());
}
