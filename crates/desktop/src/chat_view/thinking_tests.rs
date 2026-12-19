use super::*;

#[test]
fn a_reasoning_delta_lands_beside_the_reply_and_not_in_it() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            prompt: "question".into(), context: String::new(), model: "fixture".into(),
            attachments: vec![], entries: vec![], status: mercury_engine::Status::Running,
        });
        app.rebuild_markdown();
        let frame = |kind: &'static str, text: &str| json!({"type": kind, "payload": {"text": text}});
        let _ = app.gateway_update(remote::Update::Event(frame("reasoning.delta", "weighing the options")));
        let _ = app.gateway_update(remote::Update::Event(frame("message.delta", "the answer")));
        let turn = app.history.turns.last().unwrap();
        assert!(matches!(&turn.entries[..], [Entry::Assistant { text, .. }] if text == "the answer"),
            "the reply holds only its own text, so the model's reasoning never reads as output");
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("weighing the options"),
            "the reasoning is kept beside the reply, where the folded pane reads it");
    });
}

#[test]
fn a_completed_reasoning_block_still_shows_when_no_text_streams() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            prompt: "question".into(), context: String::new(), model: "fixture".into(),
            attachments: vec![], entries: vec![], status: mercury_engine::Status::Running,
        });
        app.rebuild_markdown();
        let event = json!({"type": "reasoning.available", "payload": {"text": "the whole block"}});
        let _ = app.gateway_update(remote::Update::Event(event));
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("the whole block"),
            "a non-streaming provider's block is the same fold");
        assert!(matches!(&app.history.turns.last().unwrap().entries[..], [Entry::Assistant { .. }]),
            "reasoning alone still opens the reply it belongs to");
    });
}
