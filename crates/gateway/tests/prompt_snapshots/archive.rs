use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

#[tokio::test]
async fn queued_turns_keep_the_summary_and_archived_output_after_owner_restart() {
    paused_summary(false).await;
}

#[tokio::test]
async fn a_protocol_change_with_waiting_turns_fences_the_old_summary() {
    paused_summary(true).await;
}

async fn paused_summary(change_protocol: bool) {
    let root = tempfile::tempdir().unwrap();
    ProfileSettings::update(
        root.path(),
        json!({"clock_tools":true,"memory_provider":"off","mcp_tools":false})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let pause = Arc::new(AtomicBool::new(false));
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post({
                let pause = pause.clone();
                let started = started.clone();
                let resume = resume.clone();
                move |state: State<Arc<Mutex<Vec<Value>>>>, body: Json<Value>| {
                    let started = started.clone();
                    let resume = resume.clone();
                    let waiting = pause.swap(false, Ordering::AcqRel);
                    async move {
                        if waiting {
                            started.notify_one();
                            resume.notified().await;
                            let (headers, data) = model(
                                state,
                                Json(json!({"messages":[{"role":"user","content":"summarize"}]})),
                            )
                            .await;
                            return (
                                headers,
                                data.replace("fixture complete", "remember the blue clock"),
                            );
                        }
                        model(state, body).await
                    }
                }
            }),
        )
        .with_state(requests.clone());
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let base_url = format!("http://{address}/v1");
    let mut process = launch(root.path(), &base_url);
    let owner = support::wait_for_owner(root.path(), Duration::from_secs(15)).await;
    let a = GatewayClient::new(ClientOptions::default());
    let b = GatewayClient::new(ClientOptions::default());
    owner.connect(&a).await.unwrap();
    owner.connect(&b).await.unwrap();
    let id = a
        .request("session.create", json!({"source":"gui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = json!({"session_id":id});
    b.request("session.resume", session.clone()).await.unwrap();
    let first = format!("invoke revoked clock{}", " material".repeat(400));
    turn(&a, &id, "clock", &first).await;
    turn(&a, &id, "recent", "recent prompt").await;

    pause.store(true, Ordering::Release);
    let mut events = b.subscribe();
    let compact = a.request("session.compress", session.clone());
    let mut pending = std::collections::HashSet::new();
    let submit = async {
        timeout(Duration::from_secs(15), started.notified())
            .await
            .unwrap();
        if change_protocol {
            let before = b.request("session.resume", session.clone()).await.unwrap();
            b.request("session.mutate", json!({
                "session_id":id,"operation":"model","request_id":"switch-protocol",
                "expected_revision":before["revision"],"expected_generation":before["execution_generation"],
                "payload":{"model":"snapshot-fixture","generation_options":{"api_protocol":"responses"}}
            })).await.unwrap();
        }
        for (key, text) in [
            ("next", "accepted during summary"),
            ("queued", "queued during summary"),
        ] {
            let receipt = b.request(
                "prompt.submit",
                json!({"session_id":id,"submission_id":key,"text":text,"queued":true}),
            )
            .await
            .unwrap();
            assert!(pending.insert(receipt["admission_id"].as_str().unwrap().to_owned()));
        }
        resume.notify_one();
    };
    let (compressed, ()) = tokio::join!(compact, submit);
    if change_protocol {
        let err = compressed.unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being summarized"),
            "{err}"
        );
        let usage = b.request("session.usage", session.clone()).await.unwrap();
        assert_eq!(usage["compressions"], 0);
        a.close();
        b.close();
        server.abort();
        return;
    }
    let compressed = compressed.unwrap();
    assert_eq!(compressed["status"], "compressed", "{compressed}");
    // This client can still receive completions from the earlier turns on client A.
    while !pending.is_empty() {
        let complete = event(&mut events, "message.complete").await;
        if pending.remove(complete["admission_id"].as_str().unwrap()) {
            assert_eq!(complete["payload"]["status"], "complete", "{complete}");
        }
    }
    let list = json!({"session_id":id,"archived_tools":true});
    let archived = a.request("session.transcript", list.clone()).await.unwrap();
    let key = archived["archived_tools"][0]["tool_result_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let lookup = json!({"session_id":id,"tool_result_ref":key});
    let output = a
        .request("session.transcript", lookup.clone())
        .await
        .unwrap();
    assert!(!output["result"].as_str().unwrap().is_empty());
    a.close();
    b.close();
    owner.stop().await.unwrap();
    process.0.wait().unwrap();

    let _restarted = launch(root.path(), &base_url);
    let owner = support::wait_for_owner(root.path(), Duration::from_secs(15)).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
        .request("session.resume", session.clone())
        .await
        .unwrap();
    let usage = client
        .request("session.usage", session.clone())
        .await
        .unwrap();
    assert_eq!(usage["compressions"], 1, "{usage}");
    assert_eq!(
        client.request("session.transcript", lookup).await.unwrap(),
        output
    );
    assert_eq!(
        client.request("session.transcript", list).await.unwrap(),
        archived
    );
    let page = client
        .request("session.transcript", session.clone())
        .await
        .unwrap();
    let messages = page["messages"].as_array().unwrap();
    for prompt in [
        first.as_str(),
        "recent prompt",
        "accepted during summary",
        "queued during summary",
    ] {
        assert_eq!(
            messages
                .iter()
                .filter(|row| row["role"] == "user" && row["content"] == prompt)
                .count(),
            1,
            "Expected one stored copy of {prompt:?}"
        );
    }
    turn(&client, &id, "after", "after the restart").await;
    let last = requests.lock().unwrap().last().unwrap().clone();
    assert!(
        last["messages"]
            .to_string()
            .contains("remember the blue clock")
    );
    assert!(
        !last["messages"]
            .to_string()
            .contains("invoke revoked clock")
    );
    let other = client.request("session.create", json!({})).await.unwrap();
    assert!(
        client
            .request(
                "session.transcript",
                json!({"session_id":other["session_id"],"tool_result_ref":key})
            )
            .await
            .is_err()
    );
    server.abort();
}
