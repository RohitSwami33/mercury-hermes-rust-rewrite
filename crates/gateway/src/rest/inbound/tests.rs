use super::*;
#[tokio::test]
async fn inbound_group_tracks_its_endpoint_across_reopen() {
    mercury_engine::models::register_cliproxyapi(&crate::report_fixture::REPORT);
    for bound in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let proxy = Config {
            kind: mercury_engine::ProviderKind::CliProxyApi,
            base_url: "http://127.0.0.1:8317/v1".into(),
            model: "profile-model".into(),
            api_key: "proxy-fixture".into(),
            cliproxyapi: Some(Default::default()),
            ..Default::default()
        };
        let store = mercury_engine::credentials::EndpointStore::open(&home.path().join("providers")).unwrap();
        store.save(Some("proxy"), "CLIProxyAPI", &proxy).unwrap();
        let config = store.config("proxy").unwrap();
        let start = || Gateway::start(GatewayConfig::new(home.path(), config.clone()));
        let gateway = start().await.unwrap();
        let select = |group: &str| gateway.shared.save_profile_model(provider_catalog::Selection {
            endpoint: bound.then(|| provider_catalog::ModelEndpoint::new(Some("proxy".into()), &config).unwrap()),
            config: config.clone(),
            group: Some(group.into()),
        }).unwrap();
        select("fixture-group");
        assert_eq!(gateway.shared.profile_model().group.as_deref(), Some("fixture-group"));
        let id = Service(gateway.shared.clone()).open_chat("group-test", None).unwrap();
        let dir = gateway.shared.library.session(&id).unwrap().directory;
        let saved = Settings::read(&dir).unwrap();
        assert_eq!(saved.model_endpoint.is_some(), bound);
        assert_eq!(saved.generation_options.provider_group.as_deref(), bound.then_some("fixture-group"));
        let session = continued_session(&gateway.shared, &id).await.unwrap();
        assert_eq!(lock(&session.settings).generation_options.provider_group.as_deref(), Some("fixture-group"));
        drop(session);
        select("other-group");
        gateway.shutdown().await.unwrap();
        let reopened = start().await.unwrap();
        let session = continued_session(&reopened.shared, &id).await.unwrap();
        let expected = if bound { "fixture-group" } else { "other-group" };
        assert_eq!(lock(&session.settings).generation_options.provider_group.as_deref(), Some(expected));
        drop(session);
        reopened.shutdown().await.unwrap();
    }
}

#[test]
fn capture_images_refuses_over_cap_sets_before_writing_blobs() {
    // Regression: capture wrote every blob before `validate_set`
    // refused the set. The caps now run on the decoded sizes first.
    let dir = tempfile::tempdir().unwrap();
    let png = |width: u32, size: usize| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.resize(size.max(data.len()), 0);
        ImageDataPart {
            name: "image.png".into(),
            media_type: "image/png".into(),
            data,
        }
    };
    let oversize = vec![
        png(1, 3 * 1024 * 1024),
        png(2, 3 * 1024 * 1024),
        png(3, 3 * 1024 * 1024),
    ];
    let error = capture_images(dir.path(), &oversize).unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    let blobs = dir.path().join("attachments");
    assert!(
        !blobs.exists() || std::fs::read_dir(&blobs).unwrap().next().is_none(),
        "refused staging wrote a blob"
    );
    // An honest set still captures.
    let staged = capture_images(dir.path(), &oversize[..2]).unwrap();
    assert_eq!(staged.len(), 2);
}
