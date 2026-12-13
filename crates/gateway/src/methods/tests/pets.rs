use super::*;

/// Seed an installed pet: `<root>/pets/<slug>/sprite.png` (a blank
/// 1536x1872 Codex sheet) plus its `pet.json`.
fn seed_pet(root: &std::path::Path, slug: &str, display_name: &str, generated: bool) {
    let dir = root.join("pets").join(slug);
    fs::create_dir_all(&dir).unwrap();
    let sheet = image::RgbaImage::new(1536, 1872);
    sheet.save(dir.join("sprite.png")).unwrap();
    fs::write(
        dir.join("pet.json"),
        json!({"displayName": display_name, "generated": generated}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn pet_gallery_local_only_lists_installed_and_the_active_record() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    // No pets yet: display off, no active slug, empty gallery — no error.
    assert_eq!(
        call("pet.gallery", json!({"localOnly": true})).await.unwrap(),
        json!({"enabled": false, "active": "", "pets": []})
    );
    assert_eq!(call("pet.info", json!({})).await.unwrap(), json!({"enabled": false}));

    seed_pet(&root, "bongo", "Bongo Cat", true);
    // Installed but not active: still off, listed with its pet.json facts.
    let gallery = call("pet.gallery", json!({"localOnly": true})).await.unwrap();
    assert_eq!(gallery["enabled"], false);
    assert_eq!(gallery["active"], "");
    assert_eq!(
        gallery["pets"],
        json!([{"slug": "bongo", "displayName": "Bongo Cat", "installed": true, "spritesheetUrl": "", "curated": null, "generated": true}])
    );

    // A canonical non-local peer may read the gallery, like the catalog
    // reads; the write verb below may not.
    let other = peer(false);
    assert!(gateway.shared.dispatch("pet.gallery", &json!({"localOnly": true}), &other).await.is_ok());

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_select_activates_an_installed_pet_through_the_shared_store() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    seed_pet(&root, "bongo", "Bongo Cat", false);

    // Another authenticated client may look, and may not adopt.
    let other = peer(false);
    assert_eq!(
        gateway.shared.dispatch("pet.select", &json!({"slug": "bongo"}), &other).await.unwrap_err().code,
        4403
    );

    let selected = call("pet.select", json!({"slug": "bongo"})).await.unwrap();
    assert_eq!(selected, json!({"ok": true, "slug": "bongo", "displayName": "Bongo Cat"}));
    // The record on disk is the desktop gallery's own `pets/active` file.
    assert_eq!(fs::read_to_string(root.join("pets").join("active")).unwrap(), "bongo");

    let gallery = call("pet.gallery", json!({"localOnly": true})).await.unwrap();
    assert_eq!(gallery["enabled"], true);
    assert_eq!(gallery["active"], "bongo");

    // Re-selecting the active pet is idempotent.
    assert_eq!(call("pet.select", json!({"slug": "bongo"})).await.unwrap(), selected);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_info_serves_the_active_sheet_and_elides_unchanged_bytes() {
    use base64::Engine as _;
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    seed_pet(&root, "bongo", "Bongo Cat", false);
    call("pet.select", json!({"slug": "bongo"})).await.unwrap();

    let info = call("pet.info", json!({})).await.unwrap();
    assert_eq!(info["enabled"], true);
    assert_eq!(info["slug"], "bongo");
    assert_eq!(info["displayName"], "Bongo Cat");
    assert_eq!(info["mime"], "image/png");
    assert_eq!(info["frameW"], 192);
    assert_eq!(info["frameH"], 208);
    assert_eq!(info["framesPerState"], 6);
    assert_eq!(info["stateRows"], json!(["idle", "running-right", "running-left", "waving", "jumping", "failed", "waiting", "running", "review"]));
    assert_eq!(info["framesByState"]["waving"], 4);
    assert_eq!(info["framesByRow"]["3"], 4);
    assert_eq!(info["loopMs"], Value::Null);
    assert_eq!(info["scale"], Value::Null);
    assert_eq!(info["spritesheetUnchanged"], false);
    let revision = info["spritesheetRevision"].as_str().unwrap().to_owned();
    assert_eq!(revision.len(), 64);
    // The payload is the sheet's real bytes, base64-encoded.
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(info["spritesheetBase64"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes, fs::read(root.join("pets").join("bongo").join("sprite.png")).unwrap());

    // Echoing the revision back elides the bytes.
    let again = call("pet.info", json!({"knownRevision": revision})).await.unwrap();
    assert_eq!(again["spritesheetUnchanged"], true);
    assert!(again.get("spritesheetBase64").is_none(), "{again}");
    assert_eq!(again["spritesheetRevision"], revision);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_verbs_refuse_bad_params_and_unknown_pets_without_touching_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    seed_pet(&root, "bongo", "Bongo Cat", false);
    call("pet.select", json!({"slug": "bongo"})).await.unwrap();

    for (method, params) in [
        ("pet.gallery", json!({"localOnly": "yes"})),
        ("pet.gallery", json!({"bogus": true})),
        ("pet.info", json!({"knownRevision": 7})),
        ("pet.select", json!({})),
        ("pet.select", json!({"slug": "  "})),
        ("pet.select", json!({"slug": "../escape"})),
        ("pet.select", json!({"slug": "has space"})),
        ("pet.select", json!({"slug": "bongo", "bogus": 1})),
    ] {
        let refused = call(method, params).await.unwrap_err();
        assert_ne!(refused.code, -32601, "{method} must answer, never -32601");
        assert_eq!(refused.code, -32602, "{method}: {}", refused.message);
    }

    // Unknown slug: not installed, and the gallery lookup (or its
    // absence offline) refuses without disturbing the active record.
    assert!(call("pet.select", json!({"slug": "no-such-pet"})).await.is_err());
    assert_eq!(fs::read_to_string(root.join("pets").join("active")).unwrap(), "bongo");
    assert!(!root.join("pets").join("no-such-pet").exists());

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_select_refuses_corrupt_or_tiny_installed_sheets_without_activating() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    seed_pet(&root, "bongo", "Bongo Cat", false);
    call("pet.select", json!({"slug": "bongo"})).await.unwrap();

    // A partial/corrupt sheet on disk (as an interrupted install could
    // leave) must be validated before activation: refused, and the
    // current active pet is untouched.
    let corrupt = root.join("pets").join("broken");
    fs::create_dir_all(&corrupt).unwrap();
    fs::write(corrupt.join("sprite.png"), b"not a png at all").unwrap();
    let refused = call("pet.select", json!({"slug": "broken"})).await.unwrap_err();
    assert!(refused.message.contains("could not be read"), "{refused:?}");
    assert_eq!(fs::read_to_string(root.join("pets").join("active")).unwrap(), "bongo");

    // A decodable but sub-frame sheet is likewise refused up front.
    let tiny = root.join("pets").join("tiny");
    fs::create_dir_all(&tiny).unwrap();
    image::RgbaImage::new(1, 1).save(tiny.join("sprite.png")).unwrap();
    let refused = call("pet.select", json!({"slug": "tiny"})).await.unwrap_err();
    assert!(refused.message.contains("too small"), "{refused:?}");
    assert_eq!(fs::read_to_string(root.join("pets").join("active")).unwrap(), "bongo");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_select_refuses_the_active_record_slug_and_gallery_survives_oversize_pet_json() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    seed_pet(&root, "bongo", "Bongo Cat", false);
    call("pet.select", json!({"slug": "bongo"})).await.unwrap();

    // "active" is the record filename, never a pet: selecting it is a
    // params refusal and the record still names the current pet.
    for slug in ["active", "Active", "con", "COM1"] {
        let refused = call("pet.select", json!({"slug": slug})).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{slug}: {refused:?}");
    }
    assert_eq!(fs::read_to_string(root.join("pets").join("active")).unwrap(), "bongo");

    // An oversize pet.json is treated as absent: the pet still lists
    // in the gallery, named by slug, instead of poisoning the read.
    let oversize = root.join("pets").join("bongo").join("pet.json");
    fs::write(&oversize, vec![b'x'; mercury_engine::pet::PET_JSON_LOCAL_MAX_BYTES + 1]).unwrap();
    let gallery = call("pet.gallery", json!({"localOnly": true})).await.unwrap();
    assert_eq!(gallery["pets"][0]["slug"], "bongo");
    assert_eq!(gallery["pets"][0]["displayName"], "bongo");
    assert_eq!(gallery["pets"][0]["generated"], false);
    assert_eq!(gallery["active"], "bongo");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pet_info_mime_comes_from_bytes_not_the_filename() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_path_buf();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    // The sniff follows magic bytes, never a filename: PNG buffers
    // sniff as png whatever they might be named (a mislabeled file is
    // not loadable by the engine's dimension probe, so this branch is
    // pinned at the helper; the integration half below pins WebP).
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::new(1536, 1872))
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
    assert_eq!(crate::methods::pets::pet_sheet_ext(&png_bytes), Some("png"));
    assert_eq!(crate::methods::pets::pet_sheet_ext(b"not an image"), None);

    let dir_path = root.join("pets").join("bongo");
    fs::create_dir_all(&dir_path).unwrap();
    image::RgbaImage::new(1536, 1872).save(dir_path.join("sprite.webp")).unwrap();
    fs::write(dir_path.join("pet.json"), json!({"displayName": "Bongo Cat"}).to_string()).unwrap();
    call("pet.select", json!({"slug": "bongo"})).await.unwrap();

    let info = call("pet.info", json!({})).await.unwrap();
    assert_eq!(info["mime"], "image/webp", "{info}");

    gateway.shutdown().await.unwrap();
}
