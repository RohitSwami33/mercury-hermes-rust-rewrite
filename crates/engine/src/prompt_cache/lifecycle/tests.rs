use super::*;

fn policy() -> crate::prompt_cache::OptimizationPlugin {
    crate::prompt_cache::OptimizationPlugin {
        refresh: mercury_optimization_plugin::refresh,
        prepare_summary: mercury_optimization_plugin::prepare_summary,
    }
}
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
                    .replace(r#""output_tokens":4"#, r#""output_tokens":1"#)
                    .replace("end_turn", if first { "end_turn" } else { "max_tokens" });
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
    session.set_optimization_plugin(Some(policy()));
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
    // Committing the same snapshot after a turn must preserve its replay.
    session.accept_committed_history(original.clone());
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
    // 4,000 cache reads, 12 full-price inputs, and one output token.
    let cost = (4000.0 * 0.3 + 12.0 * 3.0 + 15.0) / 1e6;
    let saved = 4000.0 * (3.75 - 0.3) / 1e6 - cost;
    assert!((estimate["estimated_keep_alive_usd"].as_f64().unwrap() - cost).abs() < 1e-12);
    assert!((estimate["estimated_savings_usd"].as_f64().unwrap() - saved).abs() < 1e-12);
    // Revoke the paid operation while an initially eligible refresh is being prepared.
    let checked = std::cell::Cell::new(false);
    let revoked = session.keep_alive_at(config.clone(), options.clone(), || {
        if checked.replace(true) {
            configure(dir.path(), &base, 0.3, false);
        }
        near
    }).await.unwrap();
    assert_eq!(revoked["sent"], false);
    assert_eq!(revoked["state"], "disabled");
    assert_eq!(seen.lock().unwrap().len(), 1);
    configure(dir.path(), &base, 0.3, true);
    let sent = call(&mut session, &config, near).await;
    assert_eq!(sent["sent"], true);
    assert_eq!(sent["usage"]["cache_read"], 4000);
    assert_eq!(sent["usage"]["keep_alive"], true);
    assert_eq!(sent["usage"]["cache_ttl"], "5m");
    assert_eq!(sent["cache"]["last_response_ms"], near);
    assert_eq!(sent["cache"]["remaining_ms"], 300_000);
    assert_eq!(sent["cache"]["state"], "unavailable");
    assert_eq!(
        call(&mut session, &config, near + 280_000).await["sent"],
        false
    );
    assert_eq!(session.history(), &original);
    let mut changed = original;
    changed.turns.clear();
    session.accept_committed_history(changed.clone());
    assert_eq!(session.history(), &changed);
    assert_eq!(call(&mut session, &config, near).await["state"], "cold");
    let records = usage::read(&chat).unwrap();
    assert_eq!(records.len(), 2);
    assert!(!records[0].keep_alive && records[1].keep_alive);
    assert_eq!(records[0].model, records[1].model);
    assert_eq!(records[0].route, records[1].route);
    let totals = usage::summary(&chat).unwrap();
    assert_eq!(totals.total.cache_read, 4000);
    assert_eq!(totals.keep_alives, 1);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1]["max_tokens"], 1);
    for field in ["system", "messages", "tools", "model"] {
        assert_eq!(seen[0][field], seen[1][field]);
    }
    drop(seen);
    task.abort();
}

#[tokio::test]
async fn refresh_misses_and_transient_failures_disarm_replay_without_retrying() {
    use axum::{http::StatusCode, response::IntoResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let app = Router::new().route("/anthropic/v1/messages", post(move || {
        let attempt = observed.fetch_add(1, Ordering::SeqCst);
        async move {
            let fixture = include_str!("../../provider/fixtures/anthropic_text.sse");
            let body = match attempt {
                0 => fixture.to_owned(),
                1 => fixture.replace(r#""input_tokens":12"#,
                    r#""input_tokens":12,"cache_read_input_tokens":200,"cache_creation_input_tokens":500"#),
                2 => fixture.replace("end_turn", "model_context_window_exceeded"),
                _ => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            ([("content-type","text/event-stream")], body).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/anthropic", listener.local_addr().unwrap());
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let home = tempfile::tempdir().unwrap();
    configure(home.path(), &base, 0.3, true);
    let chat = home.path().join("chat");
    let mut session = Session::open_for_profile(&chat, None, home.path()).unwrap();
    session.set_optimization_plugin(Some(policy()));
    let config = Config {
        base_url: base,
        model: "claude-fixture".into(),
        api_key: "test-key".into(),
        ..Default::default()
    };
    let provider = Provider::new(config.clone()).unwrap();
    for attempt in 0..4 {
        session.cache_clock = Clock::capture(
            &provider,
            &session.settings,
            0,
            attempt,
            Usage {
                cache_read: 4000,
                ..Default::default()
            },
            Some(json!({"model":config.model,"messages":[{"role":"user","content":"hello"}]})),
        );
        let result = session
            .keep_alive_at(config.clone(), GenerationOptions::default(), || 270_000)
            .await;
        if attempt == 2 {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("context window limit"), "{error:#}");
            let rows = usage::read(&chat).unwrap();
            assert_eq!(rows.len(), 3);
            assert!(rows[2].keep_alive);
            assert_eq!(rows[2].usage.output, 4);
        } else if attempt == 3 {
            assert!(result.is_err());
        } else {
            let response = result.unwrap();
            assert_eq!(response["sent"], true);
            assert_eq!(response["cache"]["state"], "cold");
        }
        assert_eq!(calls.load(Ordering::SeqCst), attempt + 1);
        assert!(session.cache_clock.is_none());
    }
    assert_eq!(usage::summary(&chat).unwrap().keep_alives, 3);
    server.abort();
}

#[tokio::test]
async fn a_cold_cache_does_not_send_a_public_refresh_request() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/anthropic".into(),
        model: "claude-fixture".into(),
        api_key: "test-key".into(),
        ..Default::default()
    };
    let mut session =
        Session::open_for_profile(&dir.path().join("chat"), None, dir.path()).unwrap();
    let status = session
        .keep_prompt_cache_alive(config, GenerationOptions::default())
        .await
        .unwrap();
    assert_eq!(status["state"], "cold");
    assert_eq!(status["sent"], false);
}

#[test]
fn estimates_require_a_matching_price_and_the_final_tenth_of_the_lifetime() {
    let home = tempfile::tempdir().unwrap();
    configure(home.path(), "http://127.0.0.1:1/anthropic", 2.0, true);
    let settings = ProfileSettings::load(home.path()).unwrap();
    let price = &settings.prompt_cache_prices[0];
    let mut clock = Clock {
        identity: [0; 32],
        routing: None,
        redact: settings.redact_secrets,
        at_ms: 10,
        turn: 0,
        tier: Tier::FiveMinutes,
        replay: Some(vec![]),
        usage: Usage {
            cache_read: 100,
            cache_write: 100,
            ..Default::default()
        },
    };
    assert_eq!(
        clock.estimate(Some(policy()), 9, Some(price))["state"],
        "expired"
    );
    assert_eq!(
        clock.estimate(Some(policy()), 10, Some(price))["state"],
        "not_economical"
    );
    assert_eq!(
        clock.estimate(Some(policy()), 10, None)["state"],
        "unpriced"
    );
    clock.tier = Tier::OneHour;
    let threshold = 10 + 3_240_000;
    assert_eq!(
        clock.estimate(Some(policy()), threshold - 1, Some(price))["state"],
        "warm"
    );
    assert_eq!(
        clock.estimate(Some(policy()), threshold, Some(price))["eligible"],
        true
    );
    assert_eq!(
        clock.estimate(Some(policy()), 3_600_010, Some(price))["state"],
        "expired"
    );
}

#[test]
fn only_personal_chats_use_prior_timing_and_retain_final_prompts() {
    use crate::{SessionInput, TurnControls};

    let home = tempfile::tempdir().unwrap();
    let chat = home.path().join("chat");
    let mut session = Session::open_for_profile(&chat, None, home.path()).unwrap();
    session.set_optimization_plugin(Some(policy()));
    session.settings.prompt_cache_ttl = "auto".into();
    let mut provider = Provider::new(Config {
        base_url: "http://127.0.0.1:1/anthropic".into(),
        model: "claude-fixture".into(),
        api_key: "test-key".into(),
        ..Default::default()
    })
    .unwrap();
    let route = crate::inference::effective_identity(&provider);
    let (events, _receiver) = async_channel::unbounded();
    usage::record(
        &chat,
        Some(&route),
        0,
        (Usage::default(), Some(Tier::OneHour)),
        &events,
    )
    .unwrap();
    let normal = TurnControls::default();
    session.configure_cache_tier(&mut provider, &route);
    assert_eq!(provider.cache_marks(), Some(Tier::OneHour));
    assert!(session.can_retain_prompt(&normal, true));
    assert!(!session.can_retain_prompt(&normal, false));
    for controls in [
        TurnControls {
            restricted: true,
            ..Default::default()
        },
        TurnControls {
            volatile_history: true,
            ..Default::default()
        },
    ] {
        assert!(!session.can_retain_prompt(&controls, true));
    }
    for (child, scheduled) in [(false, true), (true, false)] {
        session.child = child;
        session.scheduled = scheduled;
        provider.set_cache_tier(Tier::OneHour);
        session.configure_cache_tier(&mut provider, &route);
        assert_eq!(provider.cache_marks(), Some(Tier::FiveMinutes));
        assert!(!session.can_retain_prompt(&normal, true));
    }
    session.child = false;
    session.scheduled = false;
    for input in [SessionInput::Channel, SessionInput::TextOnly] {
        session.input = input;
        assert!(!session.can_retain_prompt(&normal, true));
    }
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
            &ProfileSettings {
                prompt_cache_prices: rates.to_vec(),
                ..Default::default()
            },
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
    let rates = std::slice::from_ref(&rate);
    assert_eq!(Tier::OneHour.supported(&config, &[]), Tier::OneHour);
    let mut other = config.clone();
    other.base_url = "http://127.0.0.1:2/anthropic".into();
    assert_eq!(Tier::OneHour.supported(&other, rates), Tier::OneHour);
    assert!(!rate.matches(&other));
    let exact = json!({"payload":"x".repeat(MAX_BODY - r#"{"payload":""}"#.len())});
    assert_eq!(capture(rates, exact).replay.unwrap().len(), 1024 * 1024);
    for body in [
        json!({"reasoning":{"enabled":true}}),
        json!({"reasoning_effort":"low"}),
    ] {
        assert!(capture(rates, body).replay.is_none());
    }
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

#[tokio::test]
async fn tightening_openrouter_policy_prevents_replay_of_a_warm_prompt() {
    let home = tempfile::tempdir().unwrap();
    let base = "https://openrouter.ai/api/v1";
    configure(home.path(), base, 0.3, true);
    let chat = home.path().join("chat");
    let mut session = Session::open_for_profile(&chat, None, home.path()).unwrap();
    session.set_optimization_plugin(Some(policy()));
    let config = Config {
        base_url: base.into(),
        model: "claude-fixture".into(),
        api_key: "unused-fixture".into(),
        ..Default::default()
    };
    ProfileSettings::update_dotted(
        home.path(),
        "provider_routing",
        json!({"data_collection":"allow"}),
    )
    .unwrap();
    let policy = |value| GenerationOptions {
        openrouter_provider: Some(json!({"data_collection": value})),
        ..Default::default()
    };
    let provider = session
        .cache_provider(config.clone(), policy("allow"))
        .unwrap();
    session.cache_clock = Clock::capture(
        &provider,
        &ProfileSettings::load(home.path()).unwrap(),
        0,
        0,
        Usage {
            cache_read: 4000,
            ..Default::default()
        },
        Some(json!({"model":config.model,"messages":[],"provider":{"data_collection":"allow"}})),
    );
    let near = 280_000;
    assert_eq!(
        session.prompt_cache_status(config.clone(), GenerationOptions::default(), near)["eligible"],
        true
    );
    assert_eq!(
        session.prompt_cache_status(config.clone(), policy("allow"), near)["eligible"],
        true
    );
    assert_eq!(
        session.prompt_cache_status(config.clone(), policy("deny"), near)["state"],
        "cold"
    );
    let result = session
        .keep_alive_at(config, policy("deny"), || near)
        .await
        .unwrap();
    assert_eq!(result["sent"], false);
    assert!(usage::read(&chat).unwrap().is_empty());
}

#[tokio::test]
async fn ordinary_metered_chat_never_arms_a_refresh_without_both_policy_and_opt_in() {
    for installed in [false, true] {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let log = calls.clone();
        let app = Router::new().route(
            "/anthropic/v1/messages",
            post(move || {
                log.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    let stream = include_str!("../../provider/fixtures/anthropic_text.sse")
                        .replace(
                            r#""input_tokens":12"#,
                            r#""cache_creation_input_tokens":4000,"input_tokens":12"#,
                        );
                    ([("content-type", "text/event-stream")], stream)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/anthropic", listener.local_addr().unwrap());
        let task = tokio::spawn(axum::serve(listener, app).into_future());
        let home = tempfile::tempdir().unwrap();
        let chat = home.path().join("chat");
        configure(home.path(), &base, 0.3, !installed);
        let config = Config {
            base_url: base,
            model: "claude-fixture".into(),
            api_key: "metered-fixture".into(),
            ..Default::default()
        };
        let mut session = Session::open_for_profile(&chat, None, home.path()).unwrap();
        if installed {
            session.set_optimization_plugin(Some(policy()));
        }
        let (tx, _rx) = async_channel::unbounded();
        session
            .turn(config.clone(), "Hello".into(), tx, CancellationToken::new())
            .await
            .unwrap();
        let clock = session.cache_clock.as_ref().unwrap();
        assert!(clock.replay.is_none());
        let near = clock.at_ms + 280_000;
        let status = session
            .keep_alive_at(config, GenerationOptions::default(), || near)
            .await
            .unwrap();
        assert_eq!(status["state"], "disabled");
        assert_eq!(status["sent"], false);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let rows = usage::read(&chat).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].usage.cache_write, 4000);
        session.cache_clock.as_mut().unwrap().replay = Some(vec![1]);
        session.set_optimization_plugin(None);
        assert!(session.cache_clock.as_ref().unwrap().replay.is_none());
        task.abort();
    }
}

#[tokio::test]
async fn saved_profile_edits_block_refresh_without_changing_the_session_options() {
    for (key, value) in [
        ("provider_routing", json!({"data_collection":"deny"})),
        (
            "provider_routing",
            json!({"models":{"claude-fixture":{"data_collection":"deny"}}}),
        ),
        ("redact_secrets", json!(true)),
    ] {
        let home = tempfile::tempdir().unwrap();
        let base = "https://openrouter.ai/api/v1";
        configure(home.path(), base, 0.3, true);
        ProfileSettings::update_dotted(home.path(), "redact_secrets", json!(false)).unwrap();
        let chat = home.path().join("chat");
        let mut session = Session::open_for_profile(&chat, None, home.path()).unwrap();
        session.set_optimization_plugin(Some(policy()));
        let config = Config {
            base_url: base.into(),
            model: "claude-fixture".into(),
            api_key: "unused-fixture".into(),
            ..Default::default()
        };
        let options = GenerationOptions::default();
        let provider = session
            .cache_provider(config.clone(), options.clone())
            .unwrap();
        session.cache_clock = Clock::capture(
            &provider,
            &session.settings,
            0,
            0,
            Usage {
                cache_read: 4000,
                ..Default::default()
            },
            Some(json!({"model":config.model,"messages":[]})),
        );
        let near = 280_000;
        assert_eq!(
            session.prompt_cache_status(config.clone(), options.clone(), near)["eligible"],
            true
        );
        ProfileSettings::update_dotted(home.path(), key, value).unwrap();
        let status = session.prompt_cache_status(config.clone(), options.clone(), near);
        assert_eq!(status["eligible"], false, "{key}");
        assert_eq!(status["state"], "cold");
        let result = session
            .keep_alive_at(config, options, || near)
            .await
            .unwrap();
        assert_eq!(result["sent"], false);
        assert!(usage::read(&chat).unwrap().is_empty());
    }
}
