use super::*;
use crate::{ConversationWriter, Turn};

fn batch(recorded: &str) -> Turn {
    let calls = ["first", "last"].map(|id| ToolCall {
        id: id.into(),
        name: "write_file".into(),
        arguments: format!(r#"{{"path":"{id}"}}"#),
    });
    Turn {
        prompt: "Save both drafts".into(),
        context: String::new(),
        model: "fixture-model".into(),
        attachments: vec![],
        message_times: vec![],
        status: Status::Running,
        entries: vec![
            Entry::Assistant {
                calls: calls.into(),
                text: String::new(),
                continuation: None,
            },
            Entry::Tool {
                id: recorded.into(),
                name: "write_file".into(),
                approved: true,
                content: None,
                result: "saved draft receipt".into(),
            },
        ],
    }
}

fn check_request(body: &Value, recorded: &str) {
    let sent = body["messages"].as_array().unwrap();
    let calls = sent
        .iter()
        .find_map(|m| m["tool_calls"].as_array())
        .unwrap();
    let replies: Vec<_> = sent.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!((calls.len(), replies.len()), (2, 2));
    for (index, id) in ["first", "last"].iter().enumerate() {
        assert_eq!(calls[index]["id"], *id);
        assert_eq!(replies[index]["tool_call_id"], *id);
        let result = replies[index]["content"].as_str().unwrap();
        if *id == recorded {
            assert_eq!(result, "saved draft receipt");
        } else {
            let warning: Value = serde_json::from_str(result).unwrap();
            let text = warning["error"].as_str().unwrap();
            assert!(text.contains("outcome is unconfirmed") && text.contains("Verify"));
        }
    }
}

#[tokio::test]
async fn missing_results_are_unconfirmed_only_in_provider_replay() -> Result<()> {
    let (send, mut requests) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            send.send(body).unwrap();
            async { sse(OPENAI_TEXT) }
        }),
    );
    let (url, server) = serve(app).await;
    let provider = Provider::new(config(format!("{url}/v1")))?;
    for recorded in ["last", "first"] {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path();
        let (writer, mut history) = ConversationWriter::open(dir)?;
        history.turns.push(batch(recorded));
        writer.save(&history)?;
        drop(writer);

        let (writer, mut recovered) = ConversationWriter::open(dir)?;
        assert_eq!(recovered.turns[0].status, Status::Interrupted);
        let durable = recovered.turns[0].clone();
        recovered.turns.push(Turn {
            prompt: "Continue".into(),
            entries: vec![],
            ..batch(recorded)
        });
        provider
            .stream_with_evidence(messages(&recovered, dir)?, &[], |_| Ok(()))
            .await?;
        check_request(&requests.try_recv()?, recorded);

        assert!(crate::context::compress(&mut recovered, 1, &provider, 1, false, dir, None).await?);
        let evidence = requests.try_recv()?["messages"][1]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(evidence.matches("saved draft receipt").count(), 1);
        assert_eq!(evidence.matches("Agent requested write_file").count(), 2);
        assert!(!evidence.contains("unconfirmed"));
        writer.save(&recovered)?;
        drop(writer);

        let (_, compacted) = ConversationWriter::open(dir)?;
        assert_eq!(compacted.turns[0], durable);
        assert_eq!(compacted.turns[0].entries.len(), 2);
        provider
            .stream_with_evidence(messages(&compacted, dir)?, &[], |_| Ok(()))
            .await?;
        let next = requests.try_recv()?;
        assert!(
            next["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["role"] != "tool" && m.get("tool_calls").is_none())
        );
        assert!(next.to_string().contains("Hello"));
        assert!(!next.to_string().contains("unconfirmed"));
        assert!(requests.try_recv().is_err());
    }
    server.abort();
    Ok(())
}

#[test]
fn a_stopped_reply_keeps_the_stop_notice_without_an_empty_frame() {
    for text in ["", " \t\n", "Saved the first draft."] {
        let mut turn = batch("first");
        turn.status = Status::Interrupted;
        turn.entries = vec![Entry::Assistant {
            text: text.into(),
            calls: vec![],
            continuation: None,
        }];
        let mut history = History::default();
        history.turns.push(turn);
        let sent = messages(&history, std::path::Path::new(".")).unwrap();
        let replies: Vec<_> = sent.iter().filter(|m| m["role"] == "assistant").collect();
        assert_eq!(replies.len(), 1);
        let note = "[The user stopped this reply before it finished.]";
        let expected = if text.trim().is_empty() { note.into() } else { format!("{text}\n\n{note}") };
        assert_eq!(replies[0]["content"], expected);
        assert!(replies[0].get("tool_calls").is_none());
    }
}

#[test]
fn a_late_duplicate_cannot_fill_another_slot_or_cross_a_user_message() {
    let mut turn = batch("last");
    turn.status = Status::Failed("interrupted".into());
    let mut extra = turn.entries[1].clone();
    if let Entry::Tool { result, .. } = &mut extra {
        *result = "duplicate receipt".into();
    }
    turn.entries.push(extra.clone());
    turn.entries.push(Entry::User {
        text: "New message".into(),
    });
    if let Entry::Tool { id, .. } = &mut extra {
        *id = "first".into();
    }
    turn.entries.push(extra);
    let mut history = History::default();
    history.turns.push(turn);
    let sent = messages(&history, std::path::Path::new(".")).unwrap();
    assert_eq!(sent[5]["content"], "New message");
    check_request(&json!({"messages":sent}), "last");
}
