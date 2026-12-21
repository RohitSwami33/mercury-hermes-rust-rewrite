use super::*;
use mercury_engine::{
    ChannelAttachment, ChannelAttachments, ChannelTurnPolicy, TurnControls,
    settings::ProfileSettings,
};
use std::sync::atomic::{AtomicBool, Ordering};

async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
    let mut requests = requests.lock().unwrap();
    requests.push(body);
    if requests.len() == 1 {
        model_reply(
            json!({"tool_calls":[{"index":0,"id":"read-1","type":"function","function":{
                "name":"read_channel_attachment","arguments":json!({"id":"file"}).to_string()
            }}]}),
            "tool_calls",
        )
    } else {
        model_reply(json!({"content":"done"}), "stop")
    }
}

#[tokio::test]
async fn channel_attachment_rechecks_access_and_file_tools_after_approval() {
    for case in ["approved", "revoked", "disabled"] {
        let (config, requests) = setup_with(post(model)).await;
        let profile = tempdir().unwrap();
        manual(profile.path());
        let mut session =
            Session::open_channel(&profile.path().join("chat"), profile.path()).unwrap();
        let current = Arc::new(AtomicBool::new(true));
        let lease = current.clone();
        let attachments = ChannelAttachments {
            files: vec![ChannelAttachment {
                id: "file".into(),
                filename: "fixture.txt".into(),
                bytes: 4,
            }],
            recheck: Arc::new(move || {
                anyhow::ensure!(lease.load(Ordering::Acquire), "Channel access revoked");
                Ok(())
            }),
            read: Arc::new(move |_, _, _| {
                assert_eq!(case, "approved", "Unexpected attachment read");
                Ok(b"page".to_vec())
            }),
        };
        let controls = TurnControls {
            channel_tools: true,
            channel_policy: ChannelTurnPolicy {
                attachments: Some(attachments),
                ..Default::default()
            },
            ..Default::default()
        };
        let (tx, rx) = async_channel::unbounded();
        let run = session.run_controlled_turn(
            config,
            Default::default(),
            "Read the file".into(),
            vec![],
            tx,
            CancellationToken::new(),
            controls,
        );
        let respond = async {
            while let Ok(event) = rx.recv().await {
                if let Event::Approval { call, answer, .. } = event {
                    assert_eq!(call.name, "read_channel_attachment");
                    if case == "revoked" {
                        current.store(false, Ordering::Release);
                    } else if case == "disabled" {
                        ProfileSettings::update(
                            profile.path(),
                            json!({"file_tools":false}).as_object().unwrap(),
                        )
                        .unwrap();
                    }
                    answer.send(true).await.unwrap();
                    return;
                }
            }
            panic!("Expected attachment approval for {case}");
        };
        let (result, ()) = tokio::join!(run, respond);
        result.unwrap();

        let turn = &session.history().turns[0];
        assert_eq!(turn.status, Status::Complete);
        let Entry::Tool {
            approved, result, ..
        } = &turn.entries[1]
        else {
            panic!("Missing attachment tool entry for {case}");
        };
        // Replaying a pending read also checks access. The saved decision must already be correct.
        assert_eq!(*approved, case == "approved", "{case}: {result}");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let last = requests[1]["messages"].as_array().unwrap().last().unwrap();
        let payload: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        if *approved {
            assert_eq!(payload["content"], "page");
        } else {
            assert_eq!(
                payload["error"], "Tool is unavailable for this turn",
                "{case}"
            );
        }
    }
}
