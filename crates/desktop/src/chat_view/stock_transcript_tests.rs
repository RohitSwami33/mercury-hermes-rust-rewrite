use super::*;

#[test]
fn stock_refresh_keeps_the_live_suffix_and_continues_after_a_correction() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let mut rows: Vec<_> = (0..100).map(|i| json!({"role":"user","content":"repeat",
            "display_metadata":{"submission_id":i.to_string()}})).collect();
        rows.extend([
            json!({"role":"user","content":"saved prompt","display_metadata":"{\"submission_id\":\"current\"}"}),
            json!({"role":"assistant","content":"🌒 look","tool_calls":[{"id":"tool","function":{"name":"read"}}]}),
            json!({"role":"tool","tool_call_id":"tool","content":"ok"}),
            json!({"role":"user","content":"redirect","display_kind":"steer"}),
        ]);
        let snap = json!({"running":true,"messages":rows,"inflight":{"user":"repeat","display_metadata":{"submission_id":"current"},
            "assistant":"🌒 look\n\nstartnext","corrections":["redirect"],"correction_offsets":[13]}});
        let history = remote::history(&snap).unwrap();
        assert_eq!(history.turns.len(),101);
        assert_eq!(history.turns.last().unwrap().prompt,"saved prompt");
        let native = json!({"native_history": history, "running":true, "messages":[], "inflight":{"user":"foreign","assistant":"foreign"}});
        assert_eq!(remote::history(&native).unwrap(),history);
        app.accept_snapshot(history);
        let _ = app.gateway_update(remote::Update::Deltas(vec![json!({"payload":{"offset":4,"text":"!"}})]));
        let turn = app.history.turns.last().unwrap();
        assert!(matches!(&turn.entries[..], [
            Entry::Assistant{text:comment, calls,..},Entry::Tool{id,..},Entry::Assistant{text:before,..},
            Entry::User{text:redirect},Entry::Assistant{text:after,..}
        ] if comment=="🌒 look" && calls.len()==1 && id=="tool" && before=="start" && redirect=="redirect" && after=="next!"));
        let separate = remote::history(&json!({"running":true,
            "messages":[{"role":"user","content":"repeat","display_metadata":{"submission_id":"old"}}],
            "inflight":{"user":"repeat","assistant":"new","display_metadata":{"submission_id":"new"}}})).unwrap();
        assert_eq!(separate.turns.len(),2);
        assert!(separate.turns[0].entries.is_empty());
    });
}

#[test]
fn streamed_output_after_a_hidden_prompt_lands_on_the_heartbeat_turn_not_the_answer() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let heartbeat = "[Heartbeat] Check the queue.";
        let history = remote::history(&json!({"running": true, "messages": [
            {"role": "user", "text": "compare the two options"},
            {"role": "assistant", "text": "ORIGINAL ANSWER"},
            {"role": "user", "text": heartbeat, "display_kind": "hidden"}
        ], "inflight": {"user": heartbeat, "display_kind": "hidden", "assistant": ""}})).unwrap();
        app.accept_snapshot(history);
        let _ = app.gateway_update(remote::Update::Deltas(vec![json!({"payload": {"offset": 0, "text": "Checking the queue."}})]));
        assert_eq!(app.history.turns.len(), 2, "the heartbeat keeps its own turn");
        assert_eq!(app.history.turns[0].status, mercury_engine::Status::Complete, "the answer keeps its status");
        assert!(app.history.turns[0].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "ORIGINAL ANSWER")), "the answer keeps its text");
        assert!(app.history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "Checking the queue.")), "the streamed output landed on the heartbeat turn");
        assert!(!app.history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::User { .. })), "no phantom user message");
    });
}

#[test]
fn a_live_hidden_heartbeat_streams_and_settles_on_its_own_turn() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let heartbeat = "[Heartbeat] Check the queue.";
        let history = remote::history(&json!({"running": true, "messages": [
            {"role": "user", "text": "compare the two options"},
            {"role": "assistant", "text": "ORIGINAL ANSWER"},
            {"role": "user", "text": heartbeat, "display_kind": "hidden"}
        ], "inflight": {"user": heartbeat, "display_kind": "hidden", "assistant": "Che"}})).unwrap();
        app.accept_snapshot(history);
        let _ = app.gateway_update(remote::Update::Deltas(vec![json!({"payload": {"offset": 3, "text": "cking the queue."}})]));
        let _ = app.gateway_update(remote::Update::Event(json!({"type": "message.complete", "payload": {"status": "complete"}})));
        assert_eq!(app.history.turns[0].status, mercury_engine::Status::Complete, "the answer stays complete");
        assert!(app.history.turns[1].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "Checking the queue.")), "the prefix and the delta joined on the heartbeat turn");
        assert_eq!(app.history.turns[1].status, mercury_engine::Status::Complete, "the terminal frame settles the heartbeat turn");
    });
}

#[test]
fn a_promptless_live_heartbeat_target_keeps_the_answer_complete_through_delta_and_terminal() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let heartbeat = "[Heartbeat] Check the queue.";
        let history = remote::history(&json!({"running": true, "messages": [
            {"role": "user", "text": "compare the two options"},
            {"role": "assistant", "text": "ORIGINAL ANSWER"}
        ], "inflight": {"user": heartbeat, "display_kind": "hidden", "assistant": "Che"}})).unwrap();
        app.accept_snapshot(history);
        let _ = app.gateway_update(remote::Update::Deltas(vec![json!({"payload": {"offset": 3, "text": "cking the queue."}})]));
        let _ = app.gateway_update(remote::Update::Event(json!({"type": "message.complete", "payload": {"status": "complete"}})));
        assert_eq!(app.history.turns[0].status, mercury_engine::Status::Complete, "the answer was never marked Running");
        assert_eq!(app.history.turns[1].prompt, "", "the live target is promptless");
        assert!(app.history.turns[1].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "Checking the queue.")));
        assert_eq!(app.history.turns[1].status, mercury_engine::Status::Complete);
    });
}

#[test]
fn a_second_live_heartbeat_does_not_reuse_the_first_completed_heartbeat_turn() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let history = remote::history(&json!({"running": true, "messages": [
            {"role": "user", "text": "compare the two options"},
            {"role": "assistant", "text": "ORIGINAL ANSWER"},
            {"role": "user", "text": "[Heartbeat] Check the queue.", "display_kind": "hidden", "display_metadata": {"submission_id": "h1"}},
            {"role": "assistant", "text": "HEARTBEAT RESULT"}
        ], "inflight": {"user": "[Heartbeat] Recheck the queue.", "display_kind": "hidden", "assistant": "Che", "display_metadata": {"submission_id": "h2"}}})).unwrap();
        app.accept_snapshot(history);
        assert_eq!(app.history.turns.len(), 3, "the second heartbeat gets its own turn instead of reusing the first");
        assert_eq!(app.history.turns[1].status, mercury_engine::Status::Complete, "the first heartbeat stays complete");
        assert!(app.history.turns[1].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "HEARTBEAT RESULT")), "the first heartbeat keeps its answer");
        assert_eq!(app.history.turns[2].prompt, "", "the second heartbeat's live target is promptless");
        assert!(app.history.turns[2].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "Che")), "the second heartbeat's prefix is reconciled");
        assert_eq!(app.history.turns[2].status, mercury_engine::Status::Running);
        let _ = app.gateway_update(remote::Update::Deltas(vec![json!({"payload": {"offset": 3, "text": "cking the queue."}})]));
        let _ = app.gateway_update(remote::Update::Event(json!({"type": "message.complete", "payload": {"status": "complete"}})));
        assert_eq!(app.history.turns[0].status, mercury_engine::Status::Complete, "the answer stays complete");
        assert_eq!(app.history.turns[1].status, mercury_engine::Status::Complete, "the first heartbeat stays complete through completion");
        assert!(app.history.turns[2].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "Checking the queue.")), "the second heartbeat's delta joined on its own turn");
        assert_eq!(app.history.turns[2].status, mercury_engine::Status::Complete, "the second heartbeat settles on its own turn");
    });
}

#[test]
fn a_live_recovery_nudge_keeps_its_prefix_on_the_interrupted_answer_through_completion() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let nudge = "[System: the reply was cut off; continue.]";
        let history = remote::history(&json!({"running": true, "messages": [
            {"role": "user", "text": "compare the two options"},
            {"role": "assistant", "text": "ORIGINAL ANSWER", "display_metadata": {"interrupted": true}},
            {"role": "user", "text": nudge, "display_kind": "hidden"}
        ], "inflight": {"user": nudge, "display_kind": "hidden", "assistant": "Re"}})).unwrap();
        app.accept_snapshot(history);
        assert_eq!(app.history.turns.len(), 1, "the nudge stays on the interrupted answer, not a second turn");
        assert!(app.history.turns[0].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "ORIGINAL ANSWER")), "the interrupted answer keeps its text");
        assert!(app.history.turns[0].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "Re")), "the streamed prefix stays on the interrupted turn");
        let _ = app.gateway_update(remote::Update::Deltas(vec![json!({"payload": {"offset": 2, "text": "suming the answer."}})]));
        let _ = app.gateway_update(remote::Update::Event(json!({"type": "message.complete", "payload": {"status": "complete"}})));
        assert!(app.history.turns[0].entries.iter().any(|entry| matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "Resuming the answer.")), "the next delta appends on the same turn");
        assert_eq!(app.history.turns[0].status, mercury_engine::Status::Complete, "the terminal frame settles the interrupted turn");
    });
}
