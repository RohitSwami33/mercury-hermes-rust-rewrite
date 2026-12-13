use super::*;

#[tokio::test]
async fn image_render_lays_out_unicode_and_kitty_or_answers_off() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let remote = peer(false);
    let mut pixels = image::RgbaImage::new(1, 2);
    pixels.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
    pixels.put_pixel(0, 1, image::Rgba([0, 255, 0, 255]));
    let image_path = dir.path().join("pair.png");
    image::DynamicImage::ImageRgba8(pixels)
        .save(&image_path)
        .unwrap();

    let unicode = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 1, "rows": 1}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(unicode["mode"], "unicode");
    assert_eq!(unicode["cols"], 1);
    assert_eq!(unicode["rows"], 1);
    assert_eq!(unicode["cells"], json!([[[255, 0, 0, 255, 0, 255, 0, 255]]]));
    assert_eq!(unicode["transmit"], Value::Null);
    assert_eq!(unicode["placeholder"], Value::Null);

    let wide = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 2, "rows": 2}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(wide["cells"].as_array().unwrap().len(), 2);
    assert_eq!(wide["cells"][0].as_array().unwrap().len(), 2);
    assert_eq!(wide["cells"][0][0].as_array().unwrap().len(), 8);

    let kitty = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 1, "rows": 1, "graphics": true, "terminal": "kitty"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(kitty["mode"], "kitty");
    let transmit = kitty["transmit"].as_str().unwrap();
    assert!(
        transmit.starts_with("\u{1b}_Ga=T,f=100,c=1,r=1,i=1,m=0;"),
        "{transmit}"
    );
    assert!(transmit.ends_with("\u{1b}\\"));
    assert_eq!(kitty["placeholder"].as_array().unwrap().len(), 1);
    assert_eq!(kitty["placeholder"][0].as_str().unwrap().chars().count(), 1);
    assert_eq!(kitty["cells"], Value::Null);

    // A kitty terminal without advertised graphics still gets unicode cells.
    let plain = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 1, "rows": 1, "terminal": "kitty"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(plain["mode"], "unicode");

    for path in [
        dir.path().join("missing.png"),
        {
            let fake = dir.path().join("fake.png");
            fs::write(&fake, b"plain text").unwrap();
            fake
        },
    ] {
        let off = shared
            .dispatch("image.render", &json!({"path": path, "cols": 1, "rows": 1}), &local)
            .await
            .unwrap();
        assert_eq!(off["mode"], "off");
        assert_eq!(off["cols"], Value::Null);
        assert_eq!(off["cells"], Value::Null);
    }

    // A FIFO answers off without blocking on a writer (metadata first,
    // never opened), and an oversized regular file answers off by the
    // same pre-check.
    #[cfg(unix)]
    {
        let fifo = dir.path().join("render.fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let off = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            shared.dispatch("image.render", &json!({"path": fifo, "cols": 1, "rows": 1}), &local),
        )
        .await
        .expect("image.render must not block on a FIFO")
        .unwrap();
        assert_eq!(off["mode"], "off");
    }
    let oversized = dir.path().join("oversized.png");
    std::fs::write(&oversized, vec![0u8; 32 * 1024 * 1024 + 1]).unwrap();
    let off = shared
        .dispatch("image.render", &json!({"path": oversized, "cols": 1, "rows": 1}), &local)
        .await
        .unwrap();
    assert_eq!(off["mode"], "off", "{off}");

    let remote_error = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 1, "rows": 1}),
            &remote,
        )
        .await
        .unwrap_err();
    assert_eq!(remote_error.code, 4403, "{remote_error:?}");
    let zero = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 0, "rows": 1}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(zero.code, -32602, "{zero:?}");
    // The shared `profile` contract key is accepted like every other verb.
    let profiled = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 1, "rows": 1, "profile": null}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(profiled["mode"], "unicode");
    let extra = shared
        .dispatch(
            "image.render",
            &json!({"path": image_path, "cols": 1, "rows": 1, "surprise": true}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(extra.code, -32602, "{extra:?}");

    gateway.shutdown().await.unwrap();
}

#[derive(Clone)]
struct ImageStub {
    hits: Arc<std::sync::atomic::AtomicUsize>,
    mode: Arc<std::sync::atomic::AtomicUsize>,
    seen: Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
    inline_url: String,
}

#[tokio::test]
async fn image_generate_probes_and_generates_through_a_loopback_provider() {
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    use base64::Engine as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // One real PNG (the petgen substrate sniffs magic bytes for the data
    // URL's media type, so stub bytes must be an honest image).
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::new(1, 1))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let inline_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png)
    );
    let hits = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stub = ImageStub {
        hits: hits.clone(),
        mode: mode.clone(),
        seen: seen.clone(),
        inline_url: inline_url.clone(),
    };
    let app = Router::new()
        .route(
            "/chat/completions",
            post(
                |State(stub): State<ImageStub>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    stub.hits.fetch_add(1, Ordering::SeqCst);
                    stub.seen.lock().unwrap().push((
                        headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned(),
                        body["model"].as_str().unwrap_or_default().to_owned(),
                        body["messages"][0]["content"][0]["text"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    ));
                    match stub.mode.load(Ordering::SeqCst) {
                        1 => Json(json!({"choices":[{"message":{"images":[{"image_url":{"url":"http://127.0.0.1:1/drawn.png"}}]}}]})).into_response(),
                        2 => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error":{"message":"provider exploded"}})),
                        )
                            .into_response(),
                        _ => Json(json!({"choices":[{"message":{"content":[{"type":"image_url","image_url":{"url":stub.inline_url}}]}}]})).into_response(),
                    }
                },
            ),
        )
        .with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url,
        model: "fixture-image-model".into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone()))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let remote = peer(false);

    let probe = shared
        .dispatch("image.generate", &json!({"probe": true}), &local)
        .await
        .unwrap();
    assert_eq!(probe["available"], true);
    assert_eq!(probe["success"], Value::Null);
    assert_eq!(probe["image"], Value::Null);
    assert_eq!(probe["image_data"], Value::Null);
    assert_eq!(probe["error"], Value::Null);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "probe must not generate");

    let generated = shared
        .dispatch(
            "image.generate",
            &json!({"prompt": "a teal owl", "aspect_ratio": "square"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(generated["available"], true);
    assert_eq!(generated["success"], true);
    assert_eq!(generated["image"], Value::Null);
    assert_eq!(generated["image_data"], inline_url);
    assert_eq!(generated["error"], Value::Null);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].0, "Bearer fixture-key", "{seen:?}");
        assert_eq!(seen[0].1, "fixture-image-model", "{seen:?}");
        assert!(
            seen[0].2.contains("a teal owl") && seen[0].2.contains("aspect ratio: square"),
            "{seen:?}"
        );
    }

    // Over the caller's cap with inline bytes and no provider URL to
    // fall back to, nothing usable is handed back: success false with
    // the explanatory error (pinned in full; the URL-present shape is
    // pinned by the helper test below).
    let capped = shared
        .dispatch(
            "image.generate",
            &json!({"prompt": "a teal owl", "max_bytes": 1}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(
        capped,
        json!({
            "available": true,
            "success": false,
            "image": Value::Null,
            "image_data": Value::Null,
            "error": "Generated image exceeds max_bytes and the provider returned no URL"
        }),
        "over-cap response mismatch"
    );

    // A missing prompt never reaches the provider.
    let promptless = shared
        .dispatch("image.generate", &json!({}), &local)
        .await
        .unwrap();
    assert_eq!(promptless["available"], true);
    assert_eq!(promptless["success"], false);
    assert_eq!(
        promptless["error"].as_str().unwrap(),
        "prompt required"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2, "promptless must not generate");

    // A plain-http result link refuses (the substrate only follows
    // https), and a provider failure answers success:false — both map
    // to the one fixed failure text: no status, provider body, URL, or
    // provider key ever reaches the caller.
    mode.store(1, Ordering::SeqCst);
    let insecure = shared
        .dispatch("image.generate", &json!({"prompt": "a teal owl"}), &local)
        .await
        .unwrap();
    assert_eq!(insecure["success"], false);
    assert_eq!(insecure["image_data"], Value::Null);
    let insecure_error = insecure["error"].as_str().unwrap();
    assert_eq!(insecure_error, "The image provider failed to generate an image");
    assert!(!insecure_error.contains("127.0.0.1"));
    assert!(!insecure_error.contains("fixture-key"));
    mode.store(2, Ordering::SeqCst);
    let refused = shared
        .dispatch("image.generate", &json!({"prompt": "a teal owl"}), &local)
        .await
        .unwrap();
    assert_eq!(refused["success"], false);
    assert_eq!(refused["available"], true);
    let refused_error = refused["error"].as_str().unwrap();
    assert_eq!(refused_error, "The image provider failed to generate an image");
    assert!(!refused_error.contains("500"));
    assert!(!refused_error.contains("provider exploded"));
    assert!(!refused_error.contains("fixture-key"));
    mode.store(0, Ordering::SeqCst);

    // Private-local only, like image.render: remote peers refuse at
    // dispatch, before any generation.
    let remote_error = shared
        .dispatch(
            "image.generate",
            &json!({"prompt": "a teal owl"}),
            &remote,
        )
        .await
        .unwrap_err();
    assert_eq!(remote_error.code, 4403, "{remote_error:?}");
    for params in [
        json!({"prompt": "x", "surprise": true}),
        json!({"probe": "yes"}),
        json!({"prompt": "x", "max_bytes": 0}),
        json!({"prompt": "x", "max_bytes": -1}),
        json!({"prompt": "x", "aspect_ratio": "diagonal"}),
        json!({"prompt": "x", "aspect_ratio": "1:2:3"}),
        json!({"prompt": "x", "aspect_ratio": "0:9"}),
        json!({"prompt": "x", "aspect_ratio": "16:9\u{1}"}),
        json!({"probe": true, "aspect_ratio": "diagonal"}),
    ] {
        let error = shared
            .dispatch("image.generate", &params, &local)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32602, "{params} {error:?}");
    }
    // Named shapes and W:H / decimal ratios pass validation (probed,
    // so nothing generates).
    for aspect in ["square", "PORTRAIT", "16:9", "9:16", "1.5", "4:3"] {
        let probed = shared
            .dispatch("image.generate", &json!({"probe": true, "aspect_ratio": aspect}), &local)
            .await
            .unwrap();
        assert_eq!(probed["available"], true, "aspect {aspect} probe failed");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 4, "probes and refusals must not generate");
    // The shared `profile` contract key is accepted like every other verb.
    let profiled = shared
        .dispatch("image.generate", &json!({"probe": true, "profile": null}), &local)
        .await
        .unwrap();
    assert_eq!(profiled["available"], true);
    // `profile_id` is an allowed contract key too.
    let profiled = shared
        .dispatch("image.generate", &json!({"probe": true, "profile_id": null}), &local)
        .await
        .unwrap();
    assert_eq!(profiled["available"], true);

    gateway.shutdown().await.unwrap();

    // Without a provider key the verb answers unavailable with the
    // configuration text and never dials the endpoint.
    let bare_dir = tempfile::tempdir().unwrap();
    let bare = Gateway::start(GatewayConfig::new(
        bare_dir.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    let bare_probe = bare
        .shared
        .dispatch("image.generate", &json!({"probe": true}), &local)
        .await
        .unwrap();
    assert_eq!(bare_probe["available"], false);
    assert_eq!(bare_probe["success"], Value::Null);
    assert!(
        bare_probe["error"]
            .as_str()
            .unwrap()
            .contains("No image provider"),
        "expected missing image provider error"
    );
    let bare_attempt = bare
        .shared
        .dispatch("image.generate", &json!({"prompt": "a teal owl"}), &local)
        .await
        .unwrap();
    assert_eq!(bare_attempt["available"], false);
    assert_eq!(bare_attempt["success"], false);
    assert_eq!(bare_attempt["image_data"], Value::Null);
    bare.shutdown().await.unwrap();
}

#[test]
fn image_generate_portal_helpers_pin_key_availability_and_over_cap_shape() {
    use super::super::images_generate::{
        configured_portal_image_config, over_cap_generate_result, portal_image_available,
    };
    let mut provider = Config {
        base_url: mercury_engine::portal::INFERENCE.into(),
        model: "configured-model".into(),
        api_key: "configured-key".into(),
        ..Default::default()
    };
    // A Portal provider with its own key is used as-is: the attempt
    // must not discard the configured key and model for the sign-in
    // resolver's defaults.
    let resolved = configured_portal_image_config(&provider, true).unwrap();
    assert_eq!(resolved.api_key, "configured-key");
    assert_eq!(resolved.model, "configured-model");
    assert_eq!(resolved.base_url, mercury_engine::portal::INFERENCE);
    // Keyless Portal falls back to sign-in resolution; the helper is
    // Portal-only (non-Portal providers keep their existing path).
    provider.api_key = String::new();
    assert!(configured_portal_image_config(&provider, true).is_none());
    assert!(configured_portal_image_config(&provider, false).is_none());

    // Probe availability is credential presence, free tier included:
    // the presence half already counts a free-tier welcome credential,
    // and a configured key counts on its own.
    assert!(portal_image_available(&provider, true), "credential present (sign-in or free tier)");
    assert!(!portal_image_available(&provider, false), "no key and no credential");
    provider.api_key = "configured-key".into();
    assert!(portal_image_available(&provider, false), "configured key alone");

    // Over-cap shape: a handed-back URL is a usable result with no
    // error; inline-only over-cap is a failure with the error kept.
    assert_eq!(
        over_cap_generate_result(Some("https://images.example.invalid/owl.png".to_owned())),
        json!({
            "available": true, "success": true,
            "image": "https://images.example.invalid/owl.png",
            "image_data": Value::Null, "error": Value::Null
        })
    );
    assert_eq!(
        over_cap_generate_result(None),
        json!({
            "available": true, "success": false,
            "image": Value::Null, "image_data": Value::Null,
            "error": "Generated image exceeds max_bytes and the provider returned no URL"
        })
    );
}

#[tokio::test]
async fn image_generate_probe_counts_a_configured_portal_key_without_network() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(
        dir.path(),
        Config {
            base_url: mercury_engine::portal::INFERENCE.into(),
            model: "configured-model".into(),
            api_key: "configured-key".into(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    let local = peer(true);
    // Probe only: a configured Portal key makes the provider available
    // with no sign-in lookup and no network generation attempt.
    let probed = gateway
        .shared
        .dispatch("image.generate", &json!({"probe": true}), &local)
        .await
        .unwrap();
    assert_eq!(
        probed,
        json!({
            "available": true, "success": Value::Null, "image": Value::Null,
            "image_data": Value::Null, "error": Value::Null
        })
    );
    gateway.shutdown().await.unwrap();
}
