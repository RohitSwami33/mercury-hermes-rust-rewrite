use super::*;

#[tokio::test]
async fn unavailable_renderer_and_invalid_input_are_explicit() {
    let error = render(None, b"%PDF-", 1, 100).await.unwrap_err();
    assert!(error.to_string().contains("pdftoppm"));
    let program = Some(Path::new("unused"));
    let error = render(program, b"text", 1, 100).await.unwrap_err();
    assert_eq!(error.to_string(), "Select a PDF document");
    let error = render(program, b"%PDF-", 0, 100).await.unwrap_err();
    assert_eq!(error.to_string(), "No attachment slots remain");
    let error = render(program, b"%PDF-", usize::MAX, 100)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Invalid PDF page limit");
}

#[tokio::test]
async fn public_entry_finds_the_renderer_and_rejects_invalid_input_before_launch() {
    // Give only this child a private PATH. The placeholder must never be executed.
    const FIXTURE: &str = "MERCURY_TEST_PDF_RENDERER";
    if let Some(path) = env::var_os(FIXTURE) {
        assert_eq!(renderer(), Some(PathBuf::from(path)));
        let error = pages(b"not a PDF", 1, 100).await.unwrap_err();
        assert_eq!(error.to_string(), "Select a PDF document");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir
        .path()
        .join(format!("pdftoppm{}", env::consts::EXE_SUFFIX));
    fs::write(&file, []).unwrap();
    let result = std::process::Command::new(env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("PATH", dir.path())
        .env(FIXTURE, &file)
        .output()
        .unwrap();
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && output.contains("1 passed"),
        "{output}"
    );
}

#[test]
fn ordered_pages_must_fit_together() {
    let dir = tempfile::tempdir().unwrap();
    let png = b"\x89PNG\r\n\x1a\n";
    let write = |n| {
        fs::write(
            dir.path().join(format!("page-{n:02}.png")),
            [png.as_slice(), &[n]].concat(),
        )
        .unwrap()
    };
    assert!(collect(dir.path(), 2, 18).is_err());
    write(2);
    assert!(collect(dir.path(), 2, 18).is_err());
    write(1);
    assert!(collect(dir.path(), 1, 18).is_err());
    assert!(collect(dir.path(), 2, 17).is_err());
    let pages = collect(dir.path(), 2, 18).unwrap();
    assert_eq!((pages[0][8], pages[1][8]), (1, 2));
    fs::write(dir.path().join("page-02.png"), b"bad image").unwrap();
    assert!(collect(dir.path(), 2, 18).is_err());
}

#[tokio::test]
async fn installed_renderer_returns_both_pages_or_an_error() {
    let Some(path) = renderer() else { return };
    let mut pdf = String::from("%PDF-1.4\n");
    let mut xref = String::from("xref\n0 5\n0000000000 65535 f \n");
    for (i, object) in [
        "/Type /Catalog /Pages 2 0 R",
        "/Type /Pages /Count 2 /Kids [3 0 R 4 0 R]",
        "/Type /Page /Parent 2 0 R /Resources <<>> /MediaBox [0 0 100 200]",
        "/Type /Page /Parent 2 0 R /Resources <<>> /MediaBox [0 0 200 100]",
    ]
    .into_iter()
    .enumerate()
    {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n<< {object} >>\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        pdf.len()
    ));
    let pages = render(Some(&path), pdf.as_bytes(), 2, 1 << 20)
        .await
        .unwrap();
    assert_eq!(pages.len(), 2);
    assert_ne!(pages[0], pages[1]);
    assert!(
        render(Some(&path), pdf.as_bytes(), 1, 1 << 20)
            .await
            .is_err()
    );
}
