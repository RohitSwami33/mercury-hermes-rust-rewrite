use super::*;
use crate::history::{Store, ToolCall};
use axum::{Json, Router, routing::post};
use std::{future::IntoFuture, sync::Arc};

fn turn(prompt: &str) -> Turn {
    Turn {
        prompt: prompt.into(),
        context: String::new(),
        model: "m".into(),
        entries: vec![Entry::Assistant {
            text: "Done".into(),
            calls: vec![],
            continuation: None,
        }],
        attachments: vec![],
        message_times: vec![],
        status: Status::Complete,
    }
}

struct Fixture {
    root: tempfile::TempDir,
    session: PathBuf,
    provider: Provider,
    log: Arc<Mutex<Vec<Value>>>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new(reply: &str, metered: bool) -> Self {
        let log = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = Arc::clone(&log);
        let reply = reply.to_owned();
        let app = Router::new().route("/v1/chat/completions", post(move |Json(body):Json<Value>| {
            let mut log = seen.lock().unwrap();
            log.push(body);
            let text = if log.len() == 1 { &reply } else { "Inline fallback" };
            let mut delta = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]});
            if metered { delta["usage"] = json!({"prompt_tokens":1200,"completion_tokens":3}); }
            async move { ([("content-type","text/event-stream")],format!("data: {delta}\n\ndata: [DONE]\n\n")) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(axum::serve(listener, app).into_future());
        let provider = Provider::new(Config {
            base_url,
            model: "m".into(),
            api_key: "fixture-meter".into(),
            ..Default::default()
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let session = root.path().join("sessions/a");
        std::fs::create_dir_all(&session).unwrap();
        let mut history = History::default();
        let mut old = turn(&"a".repeat(4200));
        old.entries = vec![
            Entry::Assistant {
                text: String::new(),
                continuation: None,
                calls: vec![ToolCall {
                    id: "call1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            },
            Entry::Tool {
                id: "call1".into(),
                name: "read_file".into(),
                approved: true,
                result: "Port 8443".into(),
                content: None,
            },
            Entry::Assistant {
                text: "The port is 8443.".into(),
                calls: vec![],
                continuation: None,
            },
        ];
        history.turns = vec![old, turn("Remember this"), turn("Now")];
        crate::create_conversation(&session, &history).unwrap();
        let fixture = Self {
            root,
            session,
            provider,
            log,
            server,
        };
        fixture.configure(100_000);
        fixture
    }

    fn configure(&self, cap: u64) {
        ProfileSettings::update(self.root.path(),json!({
            "memory_provider":"off","mcp_tools":false,
            "prompt_cache_prices":[{"base_url":self.provider.config().base_url,"model":"m",
                "input":1.0,"output":2.0,"cache_read":0.1,"write_5m":1.25,"prepare_summary_budget_micros":cap}]
        }).as_object().unwrap()).unwrap();
    }

    fn settings(&self) -> ProfileSettings {
        ProfileSettings::load(self.root.path()).unwrap()
    }
    fn job(&self) -> SummaryPreparation {
        let plan = Plan::capture(
            &self.provider,
            &self.settings(),
            Usage {
                input: 2400,
                ..Default::default()
            },
            3000,
            2,
        )
        .unwrap();
        SummaryPreparation {
            plan,
            session: self.session.clone(),
            previous: None,
        }
    }
    async fn run(&self) -> bool {
        self.job()
            .run(CancellationToken::new(), |_| true)
            .await
            .unwrap()
    }
    fn history(&self) -> History {
        crate::read_history(&self.session).unwrap()
    }
    fn count(&self) -> usize {
        self.log.lock().unwrap().len()
    }
}

#[tokio::test]
async fn concurrent_preparation_survives_reopen_and_saves_both_foreground_requests() {
    let f = Fixture::new("Use port 8443.", true).await;
    let (left, right) = tokio::join!(f.run(), f.run());
    assert_ne!(left, right);
    assert!(!f.run().await);
    assert_eq!(f.count(), 1);
    let request = f.log.lock().unwrap()[0].clone();
    assert_eq!(request["max_tokens"], 1024);
    assert_eq!(request["stream_options"]["include_usage"], true);
    assert!(request.get("tools").is_none());
    assert!(
        request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Port 8443")
    );
    let usage = usage::summary(&f.session).unwrap();
    assert_eq!(
        (usage.prepared_summaries, usage.prepared_summary_micros),
        (1, 1206)
    );
    assert_eq!((usage.total.input, usage.total.output), (1200, 3));
    let (store, mut history) = Store::open(&f.session).unwrap();
    assert!(history.active_summary().is_none());
    history.turns.push(turn("Later"));
    store.save(&history).unwrap();
    drop(store);
    let mut manual = f.history();
    assert!(
        compress_history_in(
            &mut manual,
            f.provider.config().clone(),
            f.root.path(),
            &f.session
        )
        .await
        .unwrap()
    );
    assert_eq!(manual.turns, history.turns);
    let summary = manual.active_summary().unwrap();
    assert_eq!(
        (summary.through, summary.text.as_str()),
        (1, "Use port 8443.")
    );
    let mut auto = f.history();
    auto.turns.push(Turn {
        status: Status::Running,
        ..turn("More")
    });
    let turns = auto.turns.clone();
    assert!(
        compress(
            &mut auto,
            4,
            &f.provider,
            3000,
            f.settings().redact_secrets,
            &f.session
        )
        .await
        .unwrap()
    );
    assert_eq!(auto.turns, turns);
    assert_eq!(auto.active_summary(), Some(summary));
    assert_eq!(f.count(), 1);
    let (store, _) = Store::open(&f.session).unwrap();
    store.save(&manual).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn changing_the_source_owner_tool_identity_or_route_prevents_reuse() {
    let f = Fixture::new("Old", true).await;
    assert!(f.run().await);
    let redact = f.settings().redact_secrets;
    let valid = |history: &mut History, provider: &Provider, path: &Path| {
        storage::read(&f.session)
            .unwrap()
            .unwrap()
            .apply(history, 2, provider, 3000, redact, path)
            .unwrap()
    };
    let mut history = f.history();
    assert!(!valid(
        &mut history,
        &f.provider,
        &f.root.path().join("sessions/fork")
    ));
    let other = tempfile::tempdir().unwrap();
    assert!(!valid(
        &mut history,
        &f.provider,
        &other.path().join("sessions/a")
    ));
    let changed = Provider::new(Config {
        api_key: "another-key".into(),
        ..f.provider.config().clone()
    })
    .unwrap();
    assert!(!valid(&mut history, &changed, &f.session));
    let Entry::Assistant { calls, .. } = &mut history.turns[0].entries[0] else {
        panic!()
    };
    calls[0].id.push('2');
    assert!(!valid(&mut history, &f.provider, &f.session));
    let mut revision = f.history();
    revision.turns[1].prompt.push('!');
    assert!(!valid(&mut revision, &f.provider, &f.session));
    let mut auto = f.history();
    auto.turns.push(Turn {
        status: Status::Running,
        ..turn(&"x".repeat(15_000))
    });
    assert!(!reuse(&mut auto, 3, &f.provider, 3000, redact, &f.session));
    assert!(
        compress(&mut history, 2, &f.provider, 3000, redact, &f.session)
            .await
            .unwrap()
    );
    assert_eq!(history.active_summary().unwrap().text, "Inline fallback");
    assert_eq!(f.count(), 2);
    f.configure(0);
    assert!(!valid(&mut f.history(), &f.provider, &f.session));
    discard_prepared_summary(&f.session).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn rewind_reset_and_in_flight_edits_retire_the_reservation() {
    let f = Fixture::new("Old", true).await;
    assert!(f.run().await);
    let (store, original) = Store::open(&f.session).unwrap();
    let mut history = original.clone();
    history.turns.pop();
    store.save(&history).unwrap();
    store.save(&original).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
    let ticket = storage::claim(&f.session, 3).unwrap().unwrap();
    let mut edit = original;
    edit.turns[0].prompt.push_str("changed topic");
    store.save(&edit).unwrap();
    let stale = Candidate {
        seen: 3,
        through: 1,
        text: "Old".into(),
        proof: [0; 32],
    };
    assert!(!storage::publish(&f.session, &ticket, &stale).unwrap());
    assert!(f.run().await);
    store.save(&History::default()).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn disabled_early_native_stopped_queued_and_over_budget_work_never_calls_the_model() {
    let f = Fixture::new("Old", true).await;
    let eligible = |provider: &Provider, tokens: u64, budget| {
        Plan::capture(
            provider,
            &f.settings(),
            Usage {
                input: tokens,
                ..Default::default()
            },
            budget,
            2,
        )
    };
    assert!(eligible(&f.provider, 2399, 3000).is_none());
    assert!(eligible(&f.provider, 999999, usize::MAX).is_none());
    let native = Provider::new_with_options(
        f.provider.config().clone(),
        models::GenerationOptions {
            api_protocol: Some("responses".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(eligible(&native, 2400, 3000).is_none());
    let stop = CancellationToken::new();
    stop.cancel();
    assert!(!f.job().run(stop, |_| true).await.unwrap());
    assert!(
        !f.job()
            .run(CancellationToken::new(), |_| false)
            .await
            .unwrap()
    );
    let captured = f.job();
    f.configure(0);
    assert!(eligible(&f.provider, 2400, 3000).is_none());
    assert!(
        !captured
            .run(CancellationToken::new(), |_| true)
            .await
            .unwrap()
    );
    f.configure(1);
    assert!(!f.run().await);
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn empty_unmetered_oversized_growing_and_stale_replies_cannot_replace_inline_work() {
    for (reply, metered) in [
        (" ".to_owned(), true),
        ("Short".to_owned(), false),
        ("x".repeat(4800), true),
        ("🍏".repeat(2049), true),
    ] {
        let f = Fixture::new(&reply, metered).await;
        assert!(!f.run().await);
        assert!(!f.run().await);
        assert_eq!(f.count(), 1);
        assert_eq!(
            usage::summary(&f.session).unwrap().prepared_summaries,
            u64::from(metered)
        );
        let mut h = f.history();
        assert!(
            compress(
                &mut h,
                2,
                &f.provider,
                3000,
                f.settings().redact_secrets,
                &f.session
            )
            .await
            .unwrap()
        );
        assert_eq!(h.active_summary().unwrap().text, "Inline fallback");
        assert_eq!(f.count(), 2);
    }
    let f = Fixture::new("Short", true).await;
    assert!(
        !f.job()
            .run(CancellationToken::new(), |_| f.count() == 0)
            .await
            .unwrap()
    );
    assert_eq!(usage::summary(&f.session).unwrap().prepared_summaries, 1);
    assert!(storage::read(&f.session).unwrap().is_none());
}
