use super::*;
use crate::{CancellationToken, settings::ProfileSettings};
use axum::{Json, Router, routing::post};
use std::{
    future::IntoFuture,
    sync::{Arc, Mutex},
};

fn configure(home: &std::path::Path, base: &str, read: f64, enabled: bool) {
    ProfileSettings::update(
        home,
        json!({
            "memory_provider":"off","mcp_tools":false,"prompt_cache_ttl":"5m",
            "prompt_cache_prices":[
                {"model":"claude-fixture","base_url":base,"input":3.0,"output":15.0,
                 "cache_read":read,"write_5m":3.75,"write_1h":6.0,"allow_keep_alive":enabled},
                {"model":"other","base_url":base,"input":9.0,"output":21.0,
                 "cache_read":1.5,"write_5m":11.0}
            ]
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn a_metered_refresh_needs_a_warm_matching_route_and_positive_savings() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests = seen.clone();
    let app = Router::new().route(
        "/anthropic/v1/messages",
        post(move |Json(body): Json<Value>| {
            let mut seen = requests.lock().unwrap();
            seen.push(body);
            let first = seen.len() == 1;
            async move {
                let usage = if first {
                    r#""cache_creation_input_tokens":4000,"input_tokens":12"#
                } else {
                    r#""cache_read_input_tokens":4000,"input_tokens":12"#
                };
                let data = include_str!("../../provider/fixtures/anthropic_text.sse")
                    .replace(r#""input_tokens":12"#, usage)
                    .replace(r#""output_tokens":4"#, r#""output_tokens":1"#);
                ([("content-type", "text/event-stream")], data)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/anthropic", listener.local_addr().unwrap());
    let task = tokio::spawn(axum::serve(listener, app).into_future());
    let dir = tempfile::tempdir().unwrap();
    let chat = dir.path().join("chat");
    let config = Config {
        base_url: base.clone(),
        model: "claude-fixture".into(),
        api_key: "metered-fixture".into(),
        ..Default::default()
    };
    configure(dir.path(), &base, 0.3, true);
    let mut session = Session::open_for_profile(&chat, None, dir.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    session
        .turn(
            config.clone(),
            "Read this once".into(),
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let at = session.cache_clock.as_ref().unwrap().at_ms;
    let near = at + 280_000;
    let options = GenerationOptions::default();
    let original = session.history().clone();
    let call = async |s: &mut Session, c: &Config, now: i64| {
        s.keep_alive_at(c.clone(), options.clone(), || now)
            .await
            .unwrap()
    };
    assert_eq!(call(&mut session, &config, at).await["state"], "warm");
    assert_eq!(
        call(&mut session, &config, at + 300_000).await["state"],
        "expired"
    );
    let unsupported = Config {
        base_url: base.replace("/anthropic", "/v1"),
        ..config.clone()
    };
    assert_eq!(
        call(&mut session, &unsupported, near).await["state"],
        "unsupported"
    );
    let key = Config {
        api_key: "changed".into(),
        ..config.clone()
    };
    assert_eq!(call(&mut session, &key, near).await["state"], "cold");
    let other = Config {
        model: "other".into(),
        ..config.clone()
    };
    let switched = call(&mut session, &other, near).await;
    assert_eq!(switched["state"], "cold");
    assert_eq!(switched["prices_per_million_usd"]["input"], 9.0);
    configure(dir.path(), &base, 3.5, true);
    assert_eq!(
        call(&mut session, &config, near).await["state"],
        "not_economical"
    );
    configure(dir.path(), &base, 0.3, false);
    assert_eq!(call(&mut session, &config, near).await["state"], "disabled");
    assert_eq!(seen.lock().unwrap().len(), 1);
    configure(dir.path(), &base, 0.3, true);
    let estimate = session.prompt_cache_status(config.clone(), options.clone(), near);
    assert!(estimate["estimated_savings_usd"].as_f64().unwrap() > 0.0);
    let sent = call(&mut session, &config, near).await;
    assert_eq!(sent["sent"], true);
    assert_eq!(sent["usage"]["cache_read"], 4000);
    assert_eq!(sent["usage"]["keep_alive"], true);
    assert_eq!(sent["usage"]["cache_ttl"], "5m");
    assert_eq!(
        call(&mut session, &config, near + 280_000).await["sent"],
        false
    );
    assert_eq!(session.history(), &original);
    let records = usage::read(&chat).unwrap();
    assert_eq!(records.len(), 2);
    assert!(!records[0].keep_alive && records[1].keep_alive);
    assert_eq!(records[0].model, records[1].model);
    assert_eq!(records[0].route, records[1].route);
    assert_eq!(usage::summary(&chat).unwrap().total.cache_read, 4000);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1]["max_tokens"], 1);
    for field in ["system", "messages", "tools", "model"] {
        assert_eq!(seen[0][field], seen[1][field]);
    }
    task.abort();
}

#[test]
fn auto_timing_does_not_migrate_between_models_or_provider_scopes() {
    let mut summary = usage::Summary::default();
    let mut row = usage::Record {
        at_ms: 0,
        turn: 0,
        model: "a".into(),
        route: "one".into(),
        cache_ttl: Some(Tier::OneHour),
        keep_alive: false,
        prepared_summary_micros: None,
        usage: Usage {
            cache_write: 44,
            ..Default::default()
        },
    };
    summary.include(&row);
    assert_eq!(
        Tier::from_summary("auto", false, &summary.timing_for("a", "one"), 100),
        Tier::OneHour
    );
    for (model, scope) in [("a", "two"), ("b", "one")] {
        assert_eq!(
            Tier::from_summary("auto", false, &summary.timing_for(model, scope), 400_000),
            Tier::FiveMinutes
        );
    }
    row.model = "b".into();
    row.cache_ttl = Some(Tier::FiveMinutes);
    summary.include(&row);
    assert_eq!(
        Tier::from_summary("auto", false, &summary, 100),
        Tier::FiveMinutes
    );
    assert_eq!(summary.total.cache_write, 88);
}

#[test]
fn disabled_and_oversized_replays_are_never_retained_and_short_only_routes_downgrade() {
    let config = Config {
        base_url: "http://127.0.0.1:1/anthropic".into(),
        model: "claude-fixture".into(),
        api_key: "fake".into(),
        ..Default::default()
    };
    let mut rate = Rates {
        base_url: config.base_url.clone(),
        model: config.model.clone(),
        input: 1.0,
        output: 2.0,
        cache_read: 0.1,
        write_5m: 1.25,
        write_1h: None,
        allow_keep_alive: false,
        prepare_summary_budget_micros: 0,
    };
    let provider = Provider::new(config.clone()).unwrap();
    let capture = |rates: &[Rates], body: Value| {
        Clock::capture(
            &provider,
            rates,
            0,
            0,
            Usage {
                cache_write: 3000,
                ..Default::default()
            },
            Some(body),
        )
        .unwrap()
    };
    assert_eq!(
        Tier::OneHour.supported(&config, std::slice::from_ref(&rate)),
        Tier::FiveMinutes
    );
    assert!(
        capture(std::slice::from_ref(&rate), json!({"small":1}))
            .replay
            .is_none()
    );
    rate.allow_keep_alive = true;
    assert!(
        capture(
            std::slice::from_ref(&rate),
            json!({"payload":"x".repeat(MAX_BODY)})
        )
        .replay
        .is_none()
    );
    assert!(
        capture(
            std::slice::from_ref(&rate),
            json!({"thinking":{"type":"enabled"}})
        )
        .replay
        .is_none()
    );
    assert!(validate(&[rate.clone(), rate.clone()]).is_err());
    rate.cache_read = -1.0;
    assert!(validate(&[rate]).is_err());
}
