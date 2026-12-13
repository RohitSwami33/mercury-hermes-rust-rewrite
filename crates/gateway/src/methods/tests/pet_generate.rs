use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// A loopback image model: every chat completion answers the same
/// magenta strip with eight separated blobs, which the engine keys,
/// crops for drafts, and slices for hatch rows. `delay` holds
/// responses open so a hatch can be cancelled mid-flight.
#[derive(Clone, Default)]
struct ImageServer {
    hits: Arc<AtomicUsize>,
    image_hits: Arc<AtomicUsize>,
    delay: Arc<AtomicBool>,
    payload: Arc<String>,
}

impl ImageServer {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
    fn image_hits(&self) -> usize {
        self.image_hits.load(Ordering::SeqCst)
    }
    fn set_delay(&self, on: bool) {
        self.delay.store(on, Ordering::SeqCst);
    }
    async fn start() -> (Self, String) {
        use axum::{Json, Router, routing::post};
        use base64::Engine as _;
        // Magenta strip, eight blue blobs with clean gutters.
        let mut strip = image::RgbaImage::from_pixel(1600, 300, image::Rgba([255, 0, 255, 255]));
        for i in 0..8u32 {
            for y in 80..220 {
                for x in 30 + i * 195..110 + i * 195 {
                    strip.put_pixel(x, y, image::Rgba([20, 40, 200, 255]));
                }
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        strip.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let payload = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png.into_inner())
        );
        let server = ImageServer {
            payload: Arc::new(payload),
            ..Default::default()
        };
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|axum::extract::State(state): axum::extract::State<ImageServer>, Json(body): Json<Value>| async move {
                    state.hits.fetch_add(1, Ordering::SeqCst);
                    if body
                        .pointer("/messages/0/content")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url"))
                    {
                        state.image_hits.fetch_add(1, Ordering::SeqCst);
                    }
                    if state.delay.load(Ordering::SeqCst) {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                    Json(json!({"choices":[{"message":{"images":[{"image_url":{"url":state.payload.as_str()}}]}}]}))
                }),
            )
            .with_state(server.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (server, base)
    }

    fn reference_data_uri() -> String {
        use base64::Engine as _;
        let mut img = image::RgbaImage::from_pixel(120, 120, image::Rgba([255, 0, 255, 255]));
        for y in 30..90 {
            for x in 40..80 {
                img.put_pixel(x, y, image::Rgba([200, 40, 20, 255]));
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png.into_inner())
        )
    }
}

async fn pet_gen_gateway() -> (tempfile::TempDir, RunningGateway, ImageServer) {
    let (server, base) = ImageServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: base,
        model: "fixture-img".into(),
        api_key: "test-key".into(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    (dir, gateway, server)
}

#[tokio::test]
async fn pet_generate_validates_before_any_network_call() {
    let (_dir, gateway, server) = pet_gen_gateway().await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    // Neither prompt nor reference: the contract's 4004, no network.
    let err = call("pet.generate", json!({})).await.unwrap_err();
    assert_eq!(err.code, 4004);
    let err = call("pet.generate", json!({"prompt": "  ", "referenceImage": ""})).await.unwrap_err();
    assert_eq!(err.code, 4004);
    // A malformed reference is a params error, not the 4004.
    let err = call("pet.generate", json!({"referenceImage": "hello"})).await.unwrap_err();
    assert_eq!(err.code, -32602);
    // Style and count validate against the engine set and the cap.
    let err = call("pet.generate", json!({"prompt": "a fox", "style": "watercolor"})).await.unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(!err.message.contains("watercolor"), "{}", err.message);
    for bad in [json!(0), json!(7), json!(-1), json!("two"), json!(2.5)] {
        let err = call("pet.generate", json!({"prompt": "a fox", "count": bad})).await.unwrap_err();
        assert_eq!(err.code, -32602);
    }
    let err = call("pet.generate", json!({"prompt": "a fox", "surprise": 1})).await.unwrap_err();
    assert_eq!(err.code, -32602);
    assert_eq!(server.hits(), 0, "validation refusals must not reach the provider");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_generate_then_hatch_installs_without_activating_and_consumes_token() {
    use base64::Engine as _;
    let (_dir, gateway, server) = pet_gen_gateway().await;
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let generated = call("pet.generate", json!({"prompt": "a round teal owl", "count": 2, "style": "pixel"})).await.unwrap();
    assert_eq!(generated["ok"], true);
    let token = generated["token"].as_str().unwrap().to_owned();
    assert!(!token.is_empty());
    assert_eq!(generated["drafts"].as_array().unwrap().len(), 2);
    assert_eq!(generated["drafts"][0]["index"], 0);
    assert_eq!(generated["drafts"][1]["index"], 1);
    for draft in generated["drafts"].as_array().unwrap() {
        let uri = draft["dataUri"].as_str().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(uri.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");
    }

    // Unknown token: 4004. Out-of-range index: invalid, token kept.
    let err = call("pet.hatch", json!({"token": "nope", "name": "Bongo"})).await.unwrap_err();
    assert_eq!(err.code, 4004);
    let err = call("pet.hatch", json!({"token": token, "name": "Bongo Cat", "index": 5})).await.unwrap_err();
    assert_eq!(err.code, -32602);
    let err = call("pet.hatch", json!({"token": token})).await.unwrap_err();
    assert_eq!(err.code, -32602, "name is required");

    let hatched = call("pet.hatch", json!({"token": token, "name": "Bongo Cat", "index": 1})).await.unwrap();
    assert_eq!(hatched["ok"], true);
    assert_eq!(hatched["slug"], "bongo-cat");
    assert_eq!(hatched["displayName"], "Bongo Cat");
    assert_eq!(hatched["warnings"], json!([]));
    let pet = &hatched["pet"];
    assert_eq!(pet["slug"], "bongo-cat");
    assert_eq!(pet["mime"], "image/png");
    assert_eq!(pet["frameW"], 192);
    assert_eq!(pet["frameH"], 208);
    assert_eq!(pet["stateRows"].as_array().unwrap().len(), 9);
    let sheet = base64::engine::general_purpose::STANDARD
        .decode(pet["spritesheetBase64"].as_str().unwrap())
        .unwrap();
    assert_eq!(&sheet[..4], b"\x89PNG");

    // Installed under the shared store, generated flag set, NOT active.
    let dir = root.join("pets").join("bongo-cat");
    assert_eq!(fs::read(dir.join("sprite.png")).unwrap(), sheet);
    let meta: Value = serde_json::from_slice(&fs::read(dir.join("pet.json")).unwrap()).unwrap();
    assert_eq!(meta["generated"], true);
    assert_eq!(meta["displayName"], "Bongo Cat");
    assert!(!root.join("pets").join("active").exists(), "hatch must not activate");

    // The token was consumed by the successful install.
    let err = call("pet.hatch", json!({"token": token, "name": "Bongo Cat"})).await.unwrap_err();
    assert_eq!(err.code, 4004);

    // Not active: no `pets/active` record names the hatched pet. (The
    // gallery read that also surfaces this lands with the pet store
    // verbs; hatch itself must never activate.)
    assert!(!root.join("pets").join("active").exists(), "hatch must not activate");

    // Reference-grounded generation sends the reference image part.
    let before = server.image_hits();
    let generated = call(
        "pet.generate",
        json!({"referenceImage": ImageServer::reference_data_uri(), "count": 1}),
    )
    .await
    .unwrap();
    assert_eq!(generated["drafts"].as_array().unwrap().len(), 1);
    assert!(server.image_hits() > before, "reference must ground the drafts");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_cancel_is_idempotent_and_generation_verbs_need_the_private_client() {
    let (_dir, gateway, _server) = pet_gen_gateway().await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    assert_eq!(call("pet.cancel", json!({})).await.unwrap(), json!({"ok": true}));
    assert_eq!(call("pet.cancel", json!({"token": "unknown"})).await.unwrap(), json!({"ok": true}));
    assert_eq!(call("pet.cancel", json!({"token": "unknown"})).await.unwrap(), json!({"ok": true}));
    assert_eq!(call("pet.cancel", json!({"token": null})).await.unwrap(), json!({"ok": true}));

    let other = peer(false);
    for (method, params) in [
        ("pet.generate", json!({"prompt": "a fox"})),
        ("pet.hatch", json!({"token": "t", "name": "Bongo"})),
        ("pet.cancel", json!({"token": "t"})),
    ] {
        let err = gateway.shared.dispatch(method, &params, &other).await.unwrap_err();
        assert_eq!(err.code, 4403, "{method}");
    }

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_cancel_token_fences_an_inflight_hatch_and_the_token_survives() {
    let (_dir, gateway, server) = pet_gen_gateway().await;
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |params: Value| {
        gateway
            .shared
            .dispatch("pet.generate", &params, &local)
            .await
    };
    let generated = call(json!({"prompt": "a sleepy fox", "count": 1})).await.unwrap();
    let token = generated["token"].as_str().unwrap().to_owned();

    server.set_delay(true);
    let shared = gateway.shared.clone();
    let hatch_peer = peer(true);
    let hatch_token = token.clone();
    let hatch = tokio::spawn(async move {
        shared
            .dispatch(
                "pet.hatch",
                &json!({"token": hatch_token, "name": "Sleepy Fox", "cancelToken": "hatch-1"}),
                &hatch_peer,
            )
            .await
    });
    // Wait until the hatch is actually drawing rows, then fence it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while server.hits() < 3 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(server.hits() >= 3, "hatch never reached the provider");
    assert_eq!(
        gateway
            .shared
            .dispatch("pet.cancel", &json!({"token": "hatch-1"}), &local)
            .await
            .unwrap(),
        json!({"ok": true})
    );
    let err = hatch.await.unwrap().unwrap_err();
    assert_eq!(err.code, 499);
    assert_eq!(err.message, "Pet generation was cancelled");
    // Nothing installed, nothing activated, token unconsumed.
    assert!(!root.join("pets").join("sleepy-fox").exists());
    assert!(!root.join("pets").join("active").exists());

    server.set_delay(false);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let hatched = call("pet.hatch", json!({"token": token, "name": "Sleepy Fox"})).await.unwrap();
    assert_eq!(hatched["slug"], "sleepy-fox");
    assert!(root.join("pets").join("sleepy-fox").join("sprite.png").exists());
    assert!(!root.join("pets").join("active").exists());

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_second_hatch_on_an_inflight_token_is_refused_and_the_winner_stays_cancellable() {
    let (_dir, gateway, server) = pet_gen_gateway().await;
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let generated = gateway
        .shared
        .dispatch("pet.generate", &json!({"prompt": "a bold fox", "count": 1}), &local)
        .await
        .unwrap();
    let token = generated["token"].as_str().unwrap().to_owned();

    server.set_delay(true);
    let shared = gateway.shared.clone();
    let hatch_peer = peer(true);
    let hatch_token = token.clone();
    let winner = tokio::spawn(async move {
        shared
            .dispatch(
                "pet.hatch",
                &json!({"token": hatch_token, "name": "Bold Fox", "cancelToken": "winner-1"}),
                &hatch_peer,
            )
            .await
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while server.hits() < 3 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(server.hits() >= 3, "winner hatch never reached the provider");

    // A parallel hatch on the same token is refused, not run.
    let refused = gateway
        .shared
        .dispatch("pet.hatch", &json!({"token": token, "name": "Bold Fox"}), &local)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4409, "{refused:?}");
    assert_eq!(refused.data["reason"], "pet_conflict");

    // The winner's alias still fences it (nothing clobbered its handle).
    assert_eq!(
        gateway.shared.dispatch("pet.cancel", &json!({"token": "winner-1"}), &local).await.unwrap(),
        json!({"ok": true})
    );
    let err = winner.await.unwrap().unwrap_err();
    assert_eq!(err.code, 499);
    assert!(!root.join("pets").join("bold-fox").exists());

    // And the token survived for a clean retry.
    server.set_delay(false);
    let hatched = gateway
        .shared
        .dispatch("pet.hatch", &json!({"token": token, "name": "Bold Fox"}), &local)
        .await
        .unwrap();
    assert_eq!(hatched["slug"], "bold-fox");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn hatch_refuses_a_bound_cancel_alias_and_clears_it_on_the_conflict_exit() {
    let (_dir, gateway, server) = pet_gen_gateway().await;
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let generate = async |prompt: &str| {
        gateway
            .shared
            .dispatch("pet.generate", &json!({"prompt": prompt, "count": 1}), &local)
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let token_a = generate("first fox").await;
    let token_b = generate("second fox").await;

    server.set_delay(true);
    let shared = gateway.shared.clone();
    let hatch_peer = peer(true);
    let first_token = token_a.clone();
    let first = tokio::spawn(async move {
        shared
            .dispatch(
                "pet.hatch",
                &json!({"token": first_token, "name": "First Fox", "cancelToken": "shared-alias"}),
                &hatch_peer,
            )
            .await
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while server.hits() < 4 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(server.hits() >= 4, "first hatch never reached the provider");
    // The alias is bound to the live hatch: a second hatch reusing it
    // on another token is refused instead of fencing ambiguously.
    let refused = gateway
        .shared
        .dispatch(
            "pet.hatch",
            &json!({"token": token_b, "name": "Second Fox", "cancelToken": "shared-alias"}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4409, "{refused:?}");
    assert!(refused.message.contains("cancelToken"), "{refused:?}");
    assert_eq!(
        gateway.shared.dispatch("pet.cancel", &json!({"token": "shared-alias"}), &local).await.unwrap(),
        json!({"ok": true})
    );
    assert_eq!(first.await.unwrap().unwrap_err().code, 499);

    // The alias was cleared when the first hatch exited, so it can be
    // bound again — and a slug-conflict exit clears it too, still
    // leaving the original pet untouched and the token hatchable.
    server.set_delay(false);
    let seeded = root.join("pets").join("taken-name");
    fs::create_dir_all(&seeded).unwrap();
    fs::write(seeded.join("pet.json"), br#"{"displayName":"Original"}"#).unwrap();
    let conflict = gateway
        .shared
        .dispatch(
            "pet.hatch",
            &json!({"token": token_b, "name": "Taken Name", "cancelToken": "shared-alias"}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.code, 4409, "{conflict:?}");
    assert_eq!(fs::read(seeded.join("pet.json")).unwrap(), br#"{"displayName":"Original"}"#);
    assert!(!seeded.join("sprite.png").exists());

    let hatched = gateway
        .shared
        .dispatch(
            "pet.hatch",
            &json!({"token": token_b, "name": "Free Name", "cancelToken": "shared-alias"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(hatched["slug"], "free-name");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn hatch_name_active_never_installs_the_active_record_slug() {
    let (_dir, gateway, _server) = pet_gen_gateway().await;
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let generated = gateway
        .shared
        .dispatch("pet.generate", &json!({"prompt": "a plain cat", "count": 1}), &local)
        .await
        .unwrap();
    let token = generated["token"].as_str().unwrap().to_owned();

    // An over-long name says so truthfully, and consumes nothing.
    let err = gateway
        .shared
        .dispatch("pet.hatch", &json!({"token": token, "name": "x".repeat(201)}), &local)
        .await
        .unwrap_err();
    assert_eq!(err.code, -32602);
    assert!(err.message.contains("too long"), "{err:?}");

    let hatched = gateway
        .shared
        .dispatch("pet.hatch", &json!({"token": token, "name": "Active"}), &local)
        .await
        .unwrap();
    assert_ne!(hatched["slug"], "active");
    assert_eq!(hatched["slug"], "pet");
    let pets = root.join("pets");
    assert!(!pets.join("active").is_dir(), "no pet directory may shadow the record");
    assert!(pets.join("pet").join("sprite.png").exists());

    gateway.shutdown().await.unwrap();
}
