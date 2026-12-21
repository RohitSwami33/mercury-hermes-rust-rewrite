use super::*;
use crate::stock_plugins::{DocumentPlugin, DocumentRenderError, RenderedPage};
use base64::{Engine as _, engine::general_purpose::STANDARD};

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    data.extend_from_slice(&13u32.to_be_bytes());
    data.extend_from_slice(b"IHDR");
    data.extend_from_slice(&width.to_be_bytes());
    data.extend_from_slice(&height.to_be_bytes());
    data
}

fn renderer_available() -> bool {
    true
}

fn renderer_missing() -> bool {
    false
}

fn render_two_pages(
    _pdf: &Path,
    dir: &Path,
    first_page: u32,
    last_page: u32,
    _timeout: Duration,
) -> Result<Vec<RenderedPage>, DocumentRenderError> {
    let last = last_page.min(first_page + 1);
    let mut pages = Vec::new();
    for page in first_page..=last {
        let path = dir.join(format!("page-{page}.png"));
        fs::write(&path, png(1 + page, 3)).unwrap();
        pages.push(RenderedPage { page, path });
    }
    Ok(pages)
}

fn render_fails(
    _pdf: &Path,
    _dir: &Path,
    _first_page: u32,
    _last_page: u32,
    _timeout: Duration,
) -> Result<Vec<RenderedPage>, DocumentRenderError> {
    Err(DocumentRenderError {
        message: "pdftoppm failed to render the PDF",
    })
}

fn render_oversize_set(
    _pdf: &Path,
    dir: &Path,
    _first_page: u32,
    _last_page: u32,
    _timeout: Duration,
) -> Result<Vec<RenderedPage>, DocumentRenderError> {
    let mut pages = Vec::new();
    for page in 1..=3u32 {
        let path = dir.join(format!("page-{page}.png"));
        let mut data = png(2 + page, 3);
        data.resize(3 * 1024 * 1024, 0);
        fs::write(&path, data).unwrap();
        pages.push(RenderedPage { page, path });
    }
    Ok(pages)
}

fn plugin(
    available: fn() -> bool,
    render: fn(&Path, &Path, u32, u32, Duration) -> Result<Vec<RenderedPage>, DocumentRenderError>,
) -> DocumentPlugin {
    DocumentPlugin { available, render }
}

async fn pdf_gateway(
    plugin: Option<DocumentPlugin>,
) -> (tempfile::TempDir, RunningGateway, String, Peer) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("agent-settings.json"),
        r#"{"memory_provider":"off"}"#,
    )
    .unwrap();
    let mut config = GatewayConfig::new(
        dir.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        },
    );
    config.document_plugin = plugin;
    let gateway = Gateway::start(config).await.unwrap();
    let local = peer(true);
    let sid = gateway
        .shared
        .dispatch("session.create", &json!({"title":"PDF"}), &local)
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway
        .shared
        .dispatch("session.resume", &json!({"session_id": &sid}), &local)
        .await
        .unwrap();
    (dir, gateway, sid, local)
}

#[tokio::test]
async fn pdf_attach_bytes_stages_rendered_pages_and_refusals_stage_nothing() {
    let (dir, gateway, sid, local) =
        pdf_gateway(Some(plugin(renderer_available, render_two_pages))).await;
    let shared = &gateway.shared;
    let encoded = STANDARD.encode(b"%PDF-1.4 fixture");
    let attached = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": &encoded, "filename": "report.pdf"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["filename"], "report.pdf");
    assert_eq!(attached["pages_attached"], 2);
    assert_eq!(
        attached["text"],
        "[User attached PDF: report.pdf (2 page(s))]"
    );
    let pages = attached["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0]["page"], 1);
    assert_eq!(pages[1]["page"], 2);
    assert_eq!(pages[0]["name"], "pdf_p1.png");
    assert_eq!(pages[0]["width"], 2);
    assert_eq!(pages[0]["height"], 3);
    assert_eq!(pages[0]["token_estimate"], 85);
    assert_eq!(attached["count"], 2);
    for page in pages {
        let bytes = fs::read(page["path"].as_str().unwrap()).unwrap();
        assert!(
            bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "staged page is a PNG"
        );
    }
    assert_eq!(
        lock(&shared.session(&sid).await.unwrap().view)
            .authority
            .staged
            .len(),
        2
    );

    // A bounded range stages only that page (already staged, so the count does not grow).
    let ranged = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "data": format!("data:application/pdf;base64,{encoded}"), "first_page": 2, "last_page": 2}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(ranged["pages_attached"], 1);
    assert_eq!(ranged["pages"][0]["page"], 2);
    assert_eq!(ranged["count"], 2);

    // Refusals stage nothing.
    let not_pdf = STANDARD.encode(b"hello");
    let refused = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": not_pdf}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.message, "payload is not a PDF", "{refused:?}");
    for params in [
        json!({"session_id": &sid}),
        json!({"session_id": &sid, "content_base64": &encoded, "surprise": true}),
        json!({"session_id": &sid, "content_base64": &encoded, "first_page": 0}),
        json!({"session_id": &sid, "content_base64": &encoded, "first_page": 1, "last_page": 26}),
        json!({"session_id": &sid, "content_base64": &encoded, "first_page": 3, "last_page": 2}),
        json!({"session_id": &sid, "content_base64": "!!!"}),
    ] {
        assert!(
            shared
                .dispatch("pdf.attach", &params, &local)
                .await
                .is_err(),
            "{params}"
        );
    }
    assert_eq!(
        lock(&shared.session(&sid).await.unwrap().view)
            .authority
            .staged
            .len(),
        2
    );
    gateway.shutdown().await.unwrap();

    // A renderer failure and a page set over the staged caps both refuse with nothing staged.
    let (_dir, gateway, sid, local) =
        pdf_gateway(Some(plugin(renderer_available, render_fails))).await;
    let refused = gateway
        .shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": &encoded}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, 5028, "{refused:?}");
    assert_eq!(refused.message, "pdftoppm failed to render the PDF");
    assert!(
        lock(&gateway.shared.session(&sid).await.unwrap().view)
            .authority
            .staged
            .is_empty()
    );
    gateway.shutdown().await.unwrap();

    let (_dir, gateway, sid, local) =
        pdf_gateway(Some(plugin(renderer_available, render_oversize_set))).await;
    let refused = gateway
        .shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": &encoded}),
            &local,
        )
        .await
        .unwrap_err();
    assert!(refused.message.contains("combined limit"), "{refused:?}");
    assert!(
        lock(&gateway.shared.session(&sid).await.unwrap().view)
            .authority
            .staged
            .is_empty()
    );
    gateway.shutdown().await.unwrap();
    drop(dir);
}

#[tokio::test]
async fn pdf_attach_path_needs_local_native() {
    let (dir, gateway, sid, resumed) =
        pdf_gateway(Some(plugin(renderer_available, render_two_pages))).await;
    let shared = &gateway.shared;
    let host_pdf = dir.path().join("host-doc.pdf");
    fs::write(&host_pdf, b"%PDF-1.4 fixture").unwrap();

    // A non-local-native canonical peer never reaches the host file, padded path spelling included.
    let remote = peer(false);
    for raw in [
        host_pdf.display().to_string(),
        format!("  {}  ", host_pdf.display()),
    ] {
        let refused = shared
            .dispatch(
                "pdf.attach",
                &json!({"session_id": &sid, "path": raw}),
                &remote,
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, 4403, "{refused:?}");
    }

    let local = resumed;
    let missing = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "path": dir.path().join("missing.pdf")}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(missing.message, "PDF not found", "{missing:?}");

    let not_pdf = dir.path().join("notes.txt");
    fs::write(&not_pdf, b"%PDF-1.4 fixture").unwrap();
    let refused = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "path": not_pdf}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.message, "not a PDF file", "{refused:?}");

    let attached = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "path": host_pdf}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(attached["pages_attached"], 2);
    assert_eq!(attached["filename"], "host-doc.pdf");
    assert_eq!(attached["pages"][0]["page"], 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdf_attach_without_a_renderer_answers_5028_and_hides_discovery() {
    let (_dir, gateway, sid, local) =
        pdf_gateway(Some(plugin(renderer_missing, render_two_pages))).await;
    let shared = &gateway.shared;
    let discovered = shared
        .dispatch("rpc.discover", &json!({}), &local)
        .await
        .unwrap();
    assert!(discovered.get("pdf.attach").is_none());
    let methods = discovered["methods"].as_array().unwrap();
    assert!(!methods.iter().any(|listed| listed == "pdf.attach"));
    let refused = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": STANDARD.encode(b"%PDF-1.4 fixture")}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, 5028, "{refused:?}");
    assert!(
        refused.message.contains("pdftoppm not installed"),
        "{refused:?}"
    );
    assert!(
        lock(&shared.session(&sid).await.unwrap().view)
            .authority
            .staged
            .is_empty()
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdf_attach_with_the_plugin_disabled_leaves_ordinary_attachments_working() {
    let (_dir, gateway, sid, local) = pdf_gateway(None).await;
    for params in [
        json!({}),
        json!({"session_id":"unattached","data":"bad"}),
        json!({"path":"notes.pdf"}),
    ] {
        let error = gateway
            .shared
            .dispatch("pdf.attach", &params, &local)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32601);
    }
    let shared = &gateway.shared;
    let discovered = shared
        .dispatch("rpc.discover", &json!({}), &local)
        .await
        .unwrap();
    assert!(discovered.get("pdf.attach").is_none());
    let methods = discovered["methods"].as_array().unwrap();
    assert!(!methods.iter().any(|listed| listed == "pdf.attach"));

    let refused = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": STANDARD.encode(b"%PDF-1.4 fixture")}),
            &local,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, -32601, "{refused:?}");

    let image = shared
        .dispatch(
            "image.attach_bytes",
            &json!({"session_id": &sid, "content_base64": STANDARD.encode(png(2, 3)), "filename": "pixel.png"}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(image["attached"], true);
    let file = shared
        .dispatch(
            "file.attach",
            &json!({"session_id": &sid, "name": "notes.txt", "data_url": "data:text/plain;base64,aGVsbG8="}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(file["attached"], true);
    assert_eq!(
        lock(&shared.session(&sid).await.unwrap().view)
            .authority
            .staged
            .len(),
        2
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdf_attach_second_capture_failure_preserves_live_and_saved_attachments() {
    let (dir, gateway, sid, local) =
        pdf_gateway(Some(plugin(renderer_available, render_two_pages))).await;
    let shared = &gateway.shared;
    shared.dispatch("image.attach_bytes",
        &json!({"session_id": &sid, "content_base64": STANDARD.encode(png(7, 8)), "filename": "prior.png"}),
        &local).await.unwrap();
    let session = shared.session(&sid).await.unwrap();
    let original = lock(&session.view).authority.staged.clone();
    assert_eq!(original.len(), 1);
    let first = Attachment::preview_bytes("pdf_p1.png".into(), &png(2, 3)).unwrap();
    let second = Attachment::preview_bytes("pdf_p2.png".into(), &png(3, 3)).unwrap();
    // Make publication fail only after the first blob was captured.
    fs::create_dir(second.blob_path(&session.dir)).unwrap();
    let error = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "data": STANDARD.encode(b"%PDF-1.4 fixture")}),
            &local,
        )
        .await
        .unwrap_err();
    assert!(error.message.contains("could not store"), "{error:?}");
    assert_eq!(lock(&session.view).authority.staged, original);
    assert!(!first.blob_path(&session.dir).exists());
    assert!(original.values().all(|a| a.data(&session.dir).is_ok()));
    drop(session);
    gateway.shutdown().await.unwrap();

    let reopened = Gateway::start(GatewayConfig::new(
        dir.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    reopened
        .shared
        .dispatch("session.resume", &json!({"session_id": &sid}), &peer(true))
        .await
        .unwrap();
    let restored = reopened.shared.session(&sid).await.unwrap();
    assert_eq!(lock(&restored.view).authority.staged, original);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdf_attach_discovery_keeps_the_peer_adapter_local() {
    let home = tempfile::tempdir().unwrap();
    let mut config = GatewayConfig::new(home.path(), Config::default());
    config.document_plugin = Some(plugin(renderer_available, render_two_pages));
    config.peer_adapter = Some(|_, _| {
        Ok(crate::peer_adapter::Adapter {
            forward: Some(Box::new(|_| Box::pin(async { Ok(Value::Null) }))),
            ..Default::default()
        })
    });
    let gateway = Gateway::start(config).await.unwrap();
    for local in [false, true] {
        let discovery = gateway.shared.discover(&peer(local));
        let methods = discovery["methods"].as_array().unwrap();
        assert_eq!(methods.contains(&json!("a2a.forward")), local);
        assert!(methods.contains(&json!("pdf.attach")));
        assert_eq!(discovery["pdf.attach"]["max_inline_bytes"], 4 * 1024 * 1024);
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdf_attach_inline_limit_fits_a_real_websocket() {
    use crate::client::{ClientOptions, GatewayClient};
    let (_dir, gateway, sid, _local) =
        pdf_gateway(Some(plugin(renderer_available, render_two_pages))).await;
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client
        .connect_local_grant(&gateway.http_url(), &ticket)
        .await
        .unwrap();
    client
        .request("session.resume", json!({"session_id": &sid}))
        .await
        .unwrap();
    let discovery = client.request("rpc.discover", json!({})).await.unwrap();
    const LIMIT: usize = 4 * 1024 * 1024;
    assert_eq!(discovery["pdf.attach"]["max_inline_bytes"], LIMIT);
    assert_eq!(discovery["pdf.attach"]["max_path_bytes"], 50 * 1024 * 1024);
    let mut pdf = b"%PDF-1.4".to_vec();
    pdf.resize(LIMIT, 0);
    let request = |bytes: &[u8]| json!({"session_id": &sid, "data": STANDARD.encode(bytes)});
    let result = client.request("pdf.attach", request(&pdf)).await.unwrap();
    assert_eq!(result["pages_attached"], 2);
    pdf.push(0);
    let error = client
        .request("pdf.attach", request(&pdf))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("PDF too large"), "{error:?}");
    client.request("rpc.discover", json!({})).await.unwrap();
    client.close();
    gateway.shutdown().await.unwrap();
}
