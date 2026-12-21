use super::*;
use crate::onboarding::Action;
use axum::{Router, http::header, routing::post};
use mercury_onboarding_plugin::{Action as Reply, Guide};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delayed_guide_reply_never_changes_the_first_prompt_or_answer() {
    if !in_isolated_profile() { return; }
    let root = test_root();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move {
        let route = post(|| async {
            let frame = serde_json::json!({"choices":[{"index":0,"delta":{"content":"Fixture answer."},"finish_reason":"stop"}]});
            ([(header::CONTENT_TYPE,"text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n"))
        });
        axum::serve(listener, Router::new().route("/v1/chat/completions", route)).await.unwrap();
    });
    let config = Config { base_url: format!("http://{addr}/v1"), model: "guide-fixture".into(), api_key: String::new(), ..Default::default() };
    Preferences::save(&config, None).unwrap();
    let gateway = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let _owner = gateway.start_profile(mercury_gateway::GatewayConfig::new(&root, config)).await.unwrap();
    let mut window = Window::new();
    window.until(|app| app.chat.ready).await;
    window.dispatch(Message::Onboarding(Action::Close));
    assert!(window.app.onboarding.guide.line().is_none());
    window.dispatch(Message::NewChat);
    window.until(|app| app.chat.ready).await;
    let id = window.app.current.as_ref().unwrap().id.clone();

    // Hold the real startup task until the normal gateway has completed the first turn.
    let delayed = window.app.update(Message::Onboarding(Action::Guide(Reply::Start)));
    assert!(window.app.onboarding.saving.is_some());
    window.send("First prompt");
    window.until(|app| !app.running && app.history.turns.len() == 1 &&
        app.history.turns[0].status == mercury_engine::Status::Complete).await;
    let history = window.app.history.clone();
    assert_eq!(history.turns[0].prompt, "First prompt");
    assert!(serde_json::to_string(&history).unwrap().contains("Fixture answer."));
    window.schedule(delayed);
    window.until(|app| app.onboarding.guide.line().is_some()).await;
    assert_eq!(window.app.history, history);
    window.dispatch(Message::Onboarding(Action::Guide(Reply::Files)));
    window.until(|app| app.onboarding.saving.is_none()).await;
    let step = window.app.onboarding.guide.line().unwrap().text;
    drop(window);

    for paused in [false, true] {
        let mut next = Window::new();
        next.until(|app| app.chat.ready).await;
        next.dispatch(Message::SelectChat(id.clone()));
        next.until(|app| app.chat.ready && app.history.turns.len() == 1).await;
        assert_eq!(next.app.history, history);
        assert_eq!(next.app.onboarding.guide, Guide::load(&root).unwrap());
        assert_eq!(next.app.onboarding.guide.line().is_none(), paused);
        if paused {
            next.dispatch(Message::Onboarding(Action::Guide(Reply::Start)));
            next.until(|app| app.onboarding.saving.is_none()).await;
        }
        assert_eq!(next.app.onboarding.guide.line().unwrap().text, step);
        next.dispatch(Message::Onboarding(Action::Guide(Reply::Skip)));
        next.until(|app| app.onboarding.saving.is_none()).await;
        assert!(next.app.onboarding.guide.line().is_none());
        assert_eq!(next.app.history, history);
    }
    provider.abort();
}
