use super::*;

#[tokio::test]
async fn agent_session_titles_stay_with_their_verified_installation_on_a_shared_socket() {
    let (_root, model, fixture, gateway) = setup().await;
    let title = "客户支持".repeat(50);
    let mut second = fixture.settings(SECOND, false);
    second["agent"] = json!(true);
    second["agent_session_title"] = json!(title);
    fixture
        .create(&gateway, "slack-two", SECOND, false, second)
        .await;
    let mut first = fixture.settings(FIRST, true);
    first["agent"] = json!(true);
    let mut peer = receiver(&fixture, &gateway, first).await;
    state(&gateway, |s| {
        s["verification"]["slack-two"]["socket"] == "ready"
    })
    .await;
    for (team, envelope, id) in [
        (FIRST, "title-first", "EvTitleFirst"),
        (SECOND, "title-second", "EvTitleSecond"),
    ] {
        peer.ack(event(team, envelope, id, "DSAME", 36, "steer wait"))
            .await;
    }
    let method = "agents.sessions.setStatus";
    until(|| fixture.calls(method).len() >= 2).await;
    let processing = fixture.calls(method);
    assert_eq!(processing.len(), 2);
    assert_eq!(fixture.service.lock().unwrap().opens, 1);
    peer.send(json!({"type":"disconnect","reason":"refresh_requested"}))
        .await;
    let mut resumed = fixture.peer().await;
    for (team, envelope, id) in [
        (FIRST, "again-first", "EvTitleFirst"),
        (SECOND, "again-second", "EvTitleSecond"),
    ] {
        resumed
            .ack(event(team, envelope, id, "DSAME", 36, "steer wait"))
            .await;
        model.release_waiting_turn();
    }
    until(|| fixture.calls(method).len() >= 4).await;
    let calls = fixture.calls(method);
    assert_eq!(calls.len(), 4);
    for team in [FIRST, SECOND] {
        let scoped: Vec<_> = calls.iter().filter(|call| call.team == team).collect();
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped[0].body["status"], "processing");
        assert_eq!(scoped[1].body["status"], "active");
        for call in scoped {
            assert_eq!(call.body["channel_id"], "DSAME");
            assert_eq!(call.body["thread_ts"], "1730000000.000036");
            if team == SECOND {
                assert_eq!(call.body["title"], title);
            } else {
                assert!(call.body.get("title").is_none());
            }
        }
    }
    assert_eq!(fixture.calls("chat.postMessage").len(), 2);
    assert!(fixture.calls("agents.sessions.rename").is_empty());
    assert_eq!(model.requests().len(), 2);
    assert_eq!(fixture.service.lock().unwrap().opens, 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_titles_are_refused_before_enrollment() {
    let (_root, _model, fixture, gateway) = setup().await;
    let long = "🪐".repeat(201);
    for (agent, stream, title) in [
        (false, false, "No Agent view"),
        (true, true, "Unsupported transport"),
        (true, false, ""),
        (true, false, "　 "),
        (true, false, "first\nsecond"),
        (true, false, "first\u{2028}second"),
        (true, false, "first\u{2029}second"),
        (true, false, long.as_str()),
    ] {
        let mut settings = fixture.settings(FIRST, true);
        settings["agent"] = json!(agent);
        settings["native_streams"] = json!(stream);
        settings["agent_session_title"] = json!(title);
        assert_eq!(
            dispatch(
                &gateway,
                "messaging.profile.slack.create",
                &json!({"name":"slack-one","settings":settings}),
                true
            )
            .await,
            Err(-32602)
        );
    }
    assert!(gateway.adapter_settings().await.unwrap().is_empty());
    gateway.shutdown().await.unwrap();
}
