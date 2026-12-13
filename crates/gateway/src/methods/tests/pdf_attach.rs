use super::*;

fn pdftoppm_available() -> bool {
    std::process::Command::new("pdftoppm")
        .arg("-v")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

/// Minimal uncompressed multi-page PDF (one text page per marker).
fn fixture_pdf(pages: u32) -> Vec<u8> {
    let mut body = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    let object = |number: u32, content: &str, body: &mut String, offsets: &mut Vec<u32>| {
        offsets.push(body.len() as u32);
        body.push_str(&format!("{number} 0 obj\n{content}\nendobj\n"));
    };
    object(1, "<< /Type /Catalog /Pages 2 0 R >>", &mut body, &mut offsets);
    let kids: Vec<String> = (0..pages).map(|index| format!("{} 0 R", 3 + index * 2)).collect();
    object(
        2,
        &format!("<< /Type /Pages /Kids [{}] /Count {pages} >>", kids.join(" ")),
        &mut body,
        &mut offsets,
    );
    for index in 0..pages {
        let page_object = 3 + index * 2;
        let content_object = page_object + 1;
        object(
            page_object,
            &format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content_object} 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>"
            ),
            &mut body,
            &mut offsets,
        );
        let stream = format!("BT /F1 24 Tf 72 720 Td (page {}) Tj ET", index + 1);
        object(
            content_object,
            &format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
            &mut body,
            &mut offsets,
        );
    }
    let xref = body.len() as u32;
    body.push_str(&format!("xref\n0 {}\n", offsets.len() + 1));
    body.push_str("0000000000 65535 f \n");
    for offset in &offsets {
        body.push_str(&format!("{offset:010} 00000 n \n"));
    }
    body.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        offsets.len() + 1
    ));
    body.into_bytes()
}

async fn pdf_gateway() -> (tempfile::TempDir, RunningGateway, String, Peer) {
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
async fn pdf_attach_bytes_stages_rendered_pages() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = pdf_gateway().await;
    let shared = &gateway.shared;
    let encoded = base64::engine::general_purpose::STANDARD.encode(fixture_pdf(2));
    let attached = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": &encoded, "filename": "report.pdf"}),
            &local,
        )
        .await;
    if !pdftoppm_available() {
        let refused = attached.unwrap_err();
        assert_eq!(refused.code, 5028, "{refused:?}");
        assert!(refused.message.contains("pdftoppm not installed"), "{refused:?}");
        gateway.shutdown().await.unwrap();
        return;
    }
    let attached = attached.unwrap();
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["filename"], "report.pdf");
    assert_eq!(attached["pages_attached"], 2);
    assert_eq!(attached["count"], 2);
    assert_eq!(attached["text"], "[User attached PDF: report.pdf (2 page(s))]");
    let pages = attached["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0]["page"], 1);
    assert_eq!(pages[1]["page"], 2);
    assert_eq!(pages[0]["name"], "pdf_p1.png");
    assert!(pages[0]["width"].as_u64().is_some_and(|width| width > 0));
    for page in pages {
        let bytes = fs::read(page["path"].as_str().unwrap()).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "staged page is a PNG");
    }
    assert_eq!(
        lock(&shared.session(&sid).await.unwrap().view).authority.staged.len(),
        2
    );

    // A bounded range stages only that page (already staged, so the
    // staged count does not grow).
    let ranged = shared
        .dispatch(
            "pdf.attach",
            &json!({"session_id": &sid, "content_base64": &encoded, "first_page": 2, "last_page": 2}),
            &local,
        )
        .await
        .unwrap();
    assert_eq!(ranged["pages_attached"], 1);
    assert_eq!(ranged["pages"][0]["page"], 2);
    assert_eq!(ranged["count"], 2);

    // Refusals stage nothing.
    let not_pdf = base64::engine::general_purpose::STANDARD.encode(b"hello");
    let refused = shared
        .dispatch("pdf.attach", &json!({"session_id": &sid, "content_base64": not_pdf}), &local)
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
            shared.dispatch("pdf.attach", &params, &local).await.is_err(),
            "{params}"
        );
    }
    assert_eq!(
        lock(&shared.session(&sid).await.unwrap().view).authority.staged.len(),
        2
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdf_attach_path_needs_local_native() {
    let (dir, gateway, sid, resumed) = pdf_gateway().await;
    let shared = &gateway.shared;
    let host_pdf = dir.path().join("host-doc.pdf");
    fs::write(&host_pdf, fixture_pdf(1)).unwrap();

    // A non-local-native canonical peer never reaches the host file,
    // padded path spelling included.
    let remote = peer(false);
    for raw in [host_pdf.display().to_string(), format!("  {}  ", host_pdf.display())] {
        let refused = shared
            .dispatch("pdf.attach", &json!({"session_id": &sid, "path": raw}), &remote)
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
    fs::write(&not_pdf, fixture_pdf(1)).unwrap();
    let refused = shared
        .dispatch("pdf.attach", &json!({"session_id": &sid, "path": not_pdf}), &local)
        .await
        .unwrap_err();
    assert_eq!(refused.message, "not a PDF file", "{refused:?}");

    let attached = shared
        .dispatch("pdf.attach", &json!({"session_id": &sid, "path": host_pdf}), &local)
        .await;
    if pdftoppm_available() {
        let attached = attached.unwrap();
        assert_eq!(attached["pages_attached"], 1);
        assert_eq!(attached["filename"], "host-doc.pdf");
        assert_eq!(attached["pages"][0]["page"], 1);
    } else {
        assert_eq!(attached.unwrap_err().code, 5028);
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pdf_attach_corrupt_pdf_answers_5028() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = pdf_gateway().await;
    let shared = &gateway.shared;
    let garbage = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 not a real pdf at all");
    let refused = shared
        .dispatch("pdf.attach", &json!({"session_id": &sid, "content_base64": garbage}), &local)
        .await
        .unwrap_err();
    if pdftoppm_available() {
        assert_eq!(refused.code, 5028, "{refused:?}");
    } else {
        assert_eq!(refused.code, 5028, "{refused:?}");
        assert!(refused.message.contains("pdftoppm not installed"), "{refused:?}");
    }
    assert!(lock(&shared.session(&sid).await.unwrap().view).authority.staged.is_empty());
    gateway.shutdown().await.unwrap();
}
