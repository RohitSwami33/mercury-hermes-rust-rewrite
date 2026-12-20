use super::*;

#[test]
fn identity_event_is_opaque_for_scoped_readers_at_the_same_sequence() {
    let identity = json!({"type":"approval.request", "seq":17, "session_id":"s",
        "replay_epoch":"epoch", "payload":{"tool_name":"ego_identity", "identity_draft":{"text":"private"}}});
    let projected = project_event(&identity, true);
    assert_eq!(projected["type"], "event.redacted");
    assert!(projected["payload"].is_null());
    assert_eq!(projected["seq"], 17);
    assert_eq!(projected["replay_epoch"], "epoch");
    assert_eq!(project_event(&identity, false), identity);
    let marker_only = json!({"type":"approval.request", "seq":18, "payload":{"identity_draft":"private"}});
    assert_eq!(project_event(&marker_only, true)["type"], "event.redacted");
    let ordinary = json!({"type":"approval.request", "seq":19, "payload":{"tool_name":"terminal"}});
    assert_eq!(project_event(&ordinary, true), ordinary);
}

#[test]
fn message_count_matches_transcript_row_count() {
    let empty = History::default();
    assert_eq!(message_count(&empty), 0);
    assert_eq!(message_count(&empty), transcript("sid", &empty, None).len());

    let mut single_prompt = History::default();
    single_prompt.turns.push(mercury_engine::Turn {
        prompt: "hello".into(),
        attachments: Vec::new(),
        context: String::new(),
        model: "test".into(),
        entries: Vec::new(),
        status: mercury_engine::Status::Complete,
        message_times: Vec::new(),
    });
    assert_eq!(message_count(&single_prompt), 1);
    assert_eq!(message_count(&single_prompt), transcript("sid", &single_prompt, None).len());

    let mut multi = single_prompt.clone();
    multi.turns.push(mercury_engine::Turn {
        prompt: "next".into(),
        attachments: Vec::new(),
        context: String::new(),
        model: "test".into(),
        entries: vec![
            Entry::Assistant { text: "reply".into(), calls: Vec::new(), continuation: None },
            Entry::Tool {
                id: "call-1".into(),
                name: "echo".into(),
                result: "ok".into(),
                approved: true,
                content: None,
            },
        ],
        status: mercury_engine::Status::Complete,
        message_times: Vec::new(),
    });
    assert_eq!(message_count(&multi), 4);
    assert_eq!(message_count(&multi), transcript("sid", &multi, None).len());
}
