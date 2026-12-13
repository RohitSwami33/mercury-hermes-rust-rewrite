//! Upstream `pdf.attach` (`tui_gateway/methods_prompt.py`): render a
//! PDF's pages to PNG with the host's `pdftoppm` (poppler-utils, the
//! same external renderer upstream uses; 5028 when it is missing) and
//! queue each page as an image in the session's staged set, exactly
//! like `image.attach` / `image.attach_bytes` stage one image. The
//! host-`path` variant names a file on this host, so it is
//! local-native only; the base64 variant stages through the session
//! like `image.attach_bytes` (members behind the `attach_files`
//! publication gate). Every page is previewed and folded against the
//! staged caps before any page is captured, so a refused call stages
//! nothing. Renderer output and paths never reach error text.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn image_params(params: &Value, allowed: &[&str], required: &[&str]) -> std::result::Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str()))
        || required.iter().any(|name| !object.contains_key(*name))
    {
        return Err(RpcError::invalid(
            "params carry missing or unexpected keys",
        ));
    }
    optional_string(params, "profile")?;
    Ok(())
}

fn sanitize_image_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_matches('.');
    let clean: String = clean.chars().take(1024).collect();
    if clean.is_empty() {
        "attachment".into()
    } else {
        clean
    }
}

fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be32 = |at: usize| -> Option<u32> {
        data.get(at..at + 4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
    };
    let le16 = |at: usize| -> Option<u32> {
        data.get(at..at + 2)
            .map(|bytes| u32::from(u16::from_le_bytes(bytes.try_into().unwrap())))
    };
    let le24 = |at: usize| -> Option<u32> {
        data.get(at..at + 3)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]))
    };
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return match data.get(12..16) {
            Some(b"VP8X") => Some((le24(24)? + 1, le24(27)? + 1)),
            Some(b"VP8 ") => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            Some(b"VP8L") => {
                let bits = u32::from_le_bytes(data.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
    }
    if data.starts_with(&[0xff, 0xd8]) {
        let mut at = 2;
        while at + 1 < data.len() {
            if data[at] != 0xff {
                at += 1;
                continue;
            }
            let mut marker_at = at + 1;
            while data.get(marker_at) == Some(&0xff) {
                marker_at += 1;
            }
            let marker = *data.get(marker_at)?;
            if marker == 0xd8 || marker == 0xd9 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
                at = marker_at + 1;
                continue;
            }
            let segment = usize::from(
                u16::from_be_bytes([
                    *data.get(marker_at + 1)?,
                    *data.get(marker_at + 2)?,
                ]),
            );
            if segment < 2 {
                return None;
            }
            if matches!(marker, 0xc0 | 0xc1 | 0xc2) {
                let height = u32::from_be_bytes([0, 0, *data.get(marker_at + 4)?, *data.get(marker_at + 5)?]);
                let width = u32::from_be_bytes([0, 0, *data.get(marker_at + 6)?, *data.get(marker_at + 7)?]);
                return Some((width, height));
            }
            at = marker_at + 1 + segment;
        }
    }
    None
}

impl Shared {
    fn stage_image(
        &self,
        session: &Arc<LiveSession>,
        peer: &Peer,
        summary: &SessionSummary,
        preview: &Attachment,
        capture: impl FnOnce() -> std::result::Result<Attachment, RpcError>,
    ) -> std::result::Result<(String, usize, Attachment), RpcError> {
        let mut view = lock(&session.view);
        if !view.authority.route.is_native()
            || view.authority.route.generation != crate::peer_routes::initial_route_generation()
        {
            let mut error = RpcError::fenced(
                "stale_route",
                "The session route changed; refresh before submitting work",
                &view,
            );
            error.data["route_generation"] = json!(view.authority.route.generation);
            return Err(error);
        }
        self.member_session_publication(peer.member, summary, &["view_session", "attach_files"], || {
            let preview_key = preview.blob_path(&session.dir).to_string_lossy().into_owned();
            if let Some(error) = crate::authority::staged_cap_error(&view.authority.staged, &preview_key, preview) {
                return Err(error);
            }
            let attachment = capture()?;
            let key = attachment.blob_path(&session.dir).to_string_lossy().into_owned();
            if attachment != *preview
                && let Some(error) = crate::authority::staged_cap_error(&view.authority.staged, &key, &attachment)
            {
                return Err(error);
            }
            if view.authority.staged.get(&key) != Some(&attachment) {
                let mut next = view.authority.clone();
                next.staged.insert(key.clone(), attachment.clone());
                next.persist(&session.writer, None)
                    .map_err(RpcError::internal)?;
                view.authority = next;
            }
            Ok((key, view.authority.staged.len(), attachment))
        })
    }
}

/// Upstream `_PDF_ATTACH_MAX_BYTES` / `_PDF_ATTACH_MAX_PAGES`.
const PDF_MAX_BYTES: u64 = 50 * 1024 * 1024;
const PDF_MAX_PAGES: u32 = 25;
const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(120);

fn render_failed(message: &'static str) -> RpcError {
    RpcError::new(5028, "render_failed", message)
}

/// Decode a base64 PDF payload under the PDF cap. An optional
/// `data:application/pdf;base64,` wrapper and all whitespace are
/// stripped, mirroring the image payload decoder; the cap refuses
/// before decoding when the base64 text is already too long. Error
/// texts are static apart from a byte count.
fn decode_pdf_base64(raw: &str) -> std::result::Result<Vec<u8>, RpcError> {
    let mut text = raw.trim();
    if text.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("data:")) {
        let rest = &text[5..];
        let valid = rest.find(',').is_some_and(|comma| {
            let header = &rest[..comma];
            const MIME: &str = "application/pdf";
            const SUFFIX: &str = ";base64";
            header.len() == MIME.len() + SUFFIX.len()
                && header.get(..MIME.len()).is_some_and(|head| head.eq_ignore_ascii_case(MIME))
                && header.get(MIME.len()..).is_some_and(|tail| tail.eq_ignore_ascii_case(SUFFIX))
        });
        if !valid {
            return Err(RpcError::invalid("data is not valid base64"));
        }
        text = &rest[rest.find(',').unwrap() + 1..];
    }
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let cap = PDF_MAX_BYTES as usize;
    let padding = cleaned.len() - cleaned.trim_end_matches('=').len();
    if padding > 2 {
        return Err(RpcError::invalid("data is not valid base64"));
    }
    if cleaned.len() > 4 * cap.div_ceil(3) {
        let estimate = cleaned
            .len()
            .saturating_mul(3)
            .saturating_div(4)
            .saturating_sub(padding);
        return Err(RpcError::invalid(format!(
            "PDF too large ({estimate} bytes; cap is {} MiB)",
            PDF_MAX_BYTES / (1024 * 1024)
        )));
    }
    let data = STANDARD
        .decode(&cleaned)
        .map_err(|_| RpcError::invalid("data is not valid base64"))?;
    if data.is_empty() {
        return Err(RpcError::invalid("decoded PDF is empty"));
    }
    if data.len() > cap {
        return Err(RpcError::invalid(format!(
            "PDF too large ({} bytes; cap is {} MiB)",
            data.len(),
            PDF_MAX_BYTES / (1024 * 1024)
        )));
    }
    if !data.starts_with(b"%PDF-") {
        return Err(RpcError::invalid("payload is not a PDF"));
    }
    Ok(data)
}

/// Upstream `_pdf_page_range`: 1-based inclusive bounds under the
/// per-call page cap. Only JSON integers count; floats and strings
/// refuse instead of truncating.
fn pdf_page_range(params: &Value) -> std::result::Result<(u32, u32), RpcError> {
    let integer = |name: &str| -> std::result::Result<Option<u64>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| RpcError::invalid("first_page and last_page must be integers")),
        }
    };
    let first = integer("first_page")?.unwrap_or(1);
    if first < 1 {
        return Err(RpcError::invalid("first_page must be >= 1"));
    }
    let first = u32::try_from(first)
        .map_err(|_| RpcError::invalid("page range exceeds cap of 25 pages per attach call"))?;
    let last = match integer("last_page")? {
        Some(last) => u32::try_from(last).map_err(|_| {
            RpcError::invalid("page range exceeds cap of 25 pages per attach call")
        })?,
        None => first + PDF_MAX_PAGES - 1,
    };
    if last < first {
        return Err(RpcError::invalid("last_page must be >= first_page"));
    }
    if last - first + 1 > PDF_MAX_PAGES {
        return Err(RpcError::invalid(
            "page range exceeds cap of 25 pages per attach call",
        ));
    }
    Ok((first, last))
}

/// Run `pdftoppm` over `pdf` into `dir/page-*.png` under a hard
/// timeout, mirroring upstream's 150 DPI render. The child gets no
/// stdin and discarded output, so a wedged renderer is killed at the
/// deadline and its stderr never reaches the caller.
fn render_pdf_pages(
    pdf: &Path,
    dir: &Path,
    first_page: u32,
    last_page: u32,
) -> std::result::Result<Vec<(u32, PathBuf)>, RpcError> {
    let prefix = dir.join("page");
    let mut child = std::process::Command::new("pdftoppm")
        .args([
            "-png",
            "-r",
            "150",
            "-f",
            &first_page.to_string(),
            "-l",
            &last_page.to_string(),
        ])
        .arg(pdf)
        .arg(&prefix)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                render_failed("pdftoppm not installed (poppler-utils package required)")
            } else {
                render_failed("pdftoppm failed to start")
            }
        })?;
    let deadline = Instant::now() + PDF_RENDER_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(render_failed("pdftoppm timed out"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(render_failed("pdftoppm failed to render the PDF"));
            }
        }
    };
    if !status.success() {
        return Err(render_failed("pdftoppm failed to render the PDF"));
    }
    let mut pages: Vec<(u32, PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|_| render_failed("pdftoppm produced no pages (corrupt PDF?)"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        let Some(number) = stem.rsplit('-').next() else {
            continue;
        };
        if !stem.starts_with("page-") || path.extension().and_then(|ext| ext.to_str()) != Some("png")
        {
            continue;
        }
        let page = number
            .parse::<u32>()
            .unwrap_or(first_page + pages.len() as u32);
        pages.push((page, path));
    }
    pages.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if pages.is_empty() {
        return Err(render_failed("pdftoppm produced no pages (corrupt PDF?)"));
    }
    Ok(pages)
}

/// Fold every previewed page against the staged caps the way
/// sequential staging would, but before anything is captured: a page
/// set that cannot fit whole refuses here and stages nothing.
fn previews_fit(
    session_dir: &Path,
    staged: &BTreeMap<String, Attachment>,
    previews: &[Attachment],
) -> std::result::Result<(), RpcError> {
    let mut virtual_staged = staged.clone();
    for preview in previews {
        let key = preview.blob_path(session_dir).to_string_lossy().into_owned();
        if let Some(error) = crate::authority::staged_cap_error(&virtual_staged, &key, preview) {
            return Err(error);
        }
        virtual_staged.insert(key, preview.clone());
    }
    Ok(())
}

struct PdfSource {
    /// The PDF to render: the caller's host file (canonicalized) for
    /// the path variant, the tempdir materialization for bytes.
    render_path: PathBuf,
    display_name: String,
}

impl Shared {
    /// Upstream `pdf.attach`: render the PDF's pages to PNG and queue
    /// them as images for the next turn, staged through the same
    /// session authority as `image.attach*`.
    pub(super) async fn native_pdf_attach(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(
            params,
            &[
                "session_id",
                "profile",
                "path",
                "content_base64",
                "data",
                "filename",
                "first_page",
                "last_page",
            ],
            &["session_id"],
        )?;
        let raw_path = optional_string(params, "path")?
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let raw_b64 = [optional_string(params, "content_base64")?, optional_string(params, "data")?]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|value| !value.is_empty())
            .map(str::to_owned);
        if raw_path.is_none() && raw_b64.is_none() {
            return Err(RpcError::invalid("path or content_base64 required"));
        }
        // The path variant reads a host file: local-native only, and
        // refused before the session resolves or the filesystem is
        // touched, exactly like `image.attach`.
        if raw_b64.is_none()
            && (peer.grant().is_some() || peer.member.is_some() || !peer.local_native)
        {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let session = self.attached(params, peer).await?;
        let (first_page, last_page) = pdf_page_range(params)?;
        let temp = tempfile::tempdir()
            .map_err(|_| RpcError::internal("could not create a staging directory"))?;
        let temp_dir = temp.path().to_owned();
        let (source, rendered) = {
            let dir = temp_dir.clone();
            let params = params.clone();
            tokio::task::spawn_blocking(move || {
                let source = blocking_source(raw_path, raw_b64, &params, &dir)?;
                let rendered = render_pdf_pages(&source.render_path, &dir, first_page, last_page)?;
                Ok::<_, RpcError>((source, rendered))
            })
            .await
            .map_err(|error| RpcError::internal(error.to_string()))??
        };
        // Preview every rendered page (bounded read, magic-byte
        // validation, dimensions) before staging any of them.
        let mut previews: Vec<Attachment> = Vec::with_capacity(rendered.len());
        let mut dimensions: Vec<Option<(u32, u32)>> = Vec::with_capacity(rendered.len());
        for (page, path) in &rendered {
            let name = format!("pdf_p{page}.png");
            let opened = std::fs::File::open(path)
                .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
            let data = Attachment::read_validated(&name, opened)
                .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
            let media = Attachment::validate_bytes(&name, &data)
                .map_err(|_| RpcError::invalid("rendered PDF page is not a readable image"))?;
            if media != "image/png" {
                return Err(RpcError::invalid("rendered PDF page is not a readable image"));
            }
            previews.push(
                Attachment::preview_bytes(name, &data)
                    .map_err(|_| RpcError::invalid("rendered PDF page is not a readable image"))?,
            );
            dimensions.push(image_dimensions(&data));
        }
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        {
            let staged = lock(&session.view).authority.staged.clone();
            previews_fit(&session.dir, &staged, &previews)?;
        }
        let mut pages: Vec<Value> = Vec::with_capacity(rendered.len());
        let mut count = 0usize;
        for (index, ((page, path), preview)) in rendered.iter().zip(&previews).enumerate() {
            let name = preview.name.clone();
            let page_path = path.clone();
            let dir = session.dir.clone();
            let (staged_path, staged_count, attachment) =
                self.stage_image(&session, peer, &summary, preview, || {
                    let opened = std::fs::File::open(&page_path)
                        .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
                    let data = Attachment::read_validated(&name, opened)
                        .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
                    Attachment::capture_bytes(&dir, name.clone(), &data)
                        .map_err(|e| RpcError::invalid(e.to_string()))
                })?;
            count = staged_count;
            let mut entry = json!({
                "path": staged_path,
                "page": page,
                "name": attachment.name.clone(),
            });
            if let Some((width, height)) = dimensions[index] {
                entry["width"] = json!(width);
                entry["height"] = json!(height);
                let tiles = if width > 0 && height > 0 {
                    usize::try_from(width).unwrap_or(usize::MAX).div_ceil(512)
                        * usize::try_from(height).unwrap_or(usize::MAX).div_ceil(512)
                } else {
                    0
                };
                entry["token_estimate"] = json!(tiles * 85);
            }
            pages.push(entry);
        }
        let pages_attached = pages.len();
        Ok(json!({
            "attached": true,
            "filename": source.display_name,
            "pages_attached": pages_attached,
            "pages": pages,
            "count": count,
            "text": format!(
                "[User attached PDF: {} ({pages_attached} page(s))]",
                source.display_name
            ),
        }))
    }
}

/// Materialize the PDF to render and its display name. The bytes
/// variant decodes under the PDF cap into the tempdir; the path
/// variant canonicalizes the host file (so `pdftoppm` never sees a
/// leading-dash relative path) after the regular-file, suffix, and
/// size checks. Error texts are fixed: the caller's path never echoes.
fn blocking_source(
    raw_path: Option<String>,
    raw_b64: Option<String>,
    params: &Value,
    temp_dir: &Path,
) -> std::result::Result<PdfSource, RpcError> {
    if let Some(raw) = raw_b64 {
        let data = decode_pdf_base64(&raw)?;
        let render_path = temp_dir.join("input.pdf");
        std::fs::write(&render_path, &data)
            .map_err(|_| RpcError::internal("could not stage the uploaded PDF"))?;
        let filename = optional_string(params, "filename")?
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let display_name = match filename {
            Some(name) => sanitize_image_name(name),
            None => "uploaded.pdf".to_owned(),
        };
        return Ok(PdfSource {
            render_path,
            display_name,
        });
    }
    let Some(raw) = raw_path else {
        return Err(RpcError::invalid("path or content_base64 required"));
    };
    let meta = std::fs::metadata(&raw).map_err(|_| RpcError::invalid("PDF not found"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid("PDF not found"));
    }
    let canonical = std::fs::canonicalize(&raw).map_err(|_| RpcError::invalid("PDF not found"))?;
    let display_name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let is_pdf = canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
    if !is_pdf {
        return Err(RpcError::invalid("not a PDF file"));
    }
    if meta.len() > PDF_MAX_BYTES {
        return Err(RpcError::invalid(format!(
            "PDF too large ({} bytes; cap is {} MiB)",
            meta.len(),
            PDF_MAX_BYTES / (1024 * 1024)
        )));
    }
    Ok(PdfSource {
        render_path: canonical,
        display_name: sanitize_image_name(&display_name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pdf_bytes(pages: u32) -> Vec<u8> {
        // Minimal uncompressed multi-page PDF: one text page per
        // marker, with a reconstructed xref (pdftoppm tolerates it).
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

    #[test]
    fn page_range_defaults_and_caps() {
        assert_eq!(pdf_page_range(&json!({})).unwrap(), (1, 25));
        assert_eq!(pdf_page_range(&json!({"first_page":3})).unwrap(), (3, 27));
        assert_eq!(pdf_page_range(&json!({"first_page":2,"last_page":5})).unwrap(), (2, 5));
        assert!(pdf_page_range(&json!({"first_page":0})).is_err());
        assert!(pdf_page_range(&json!({"first_page":5,"last_page":4})).is_err());
        assert!(pdf_page_range(&json!({"first_page":1,"last_page":26})).is_err());
        assert!(pdf_page_range(&json!({"first_page":1.5})).is_err());
        assert!(pdf_page_range(&json!({"first_page":"1"})).is_err());
        assert!(pdf_page_range(&json!({"last_page":true})).is_err());
    }

    #[test]
    fn decode_refuses_non_pdf_and_bad_base64() {
        use base64::Engine as _;
        let text = STANDARD.encode(b"not a pdf at all");
        let refused = decode_pdf_base64(&text).unwrap_err();
        assert_eq!(refused.message, "payload is not a PDF", "{refused:?}");
        assert!(decode_pdf_base64("!!!").is_err());
        assert!(decode_pdf_base64("").is_err());
        let pdf = STANDARD.encode(pdf_bytes(1));
        assert!(decode_pdf_base64(&pdf).unwrap().starts_with(b"%PDF-"));
        let wrapped = format!("data:application/pdf;base64,{pdf}");
        assert!(decode_pdf_base64(&wrapped).is_ok());
        let wrong_wrap = format!("data:image/png;base64,{pdf}");
        assert!(decode_pdf_base64(&wrong_wrap).is_err());
    }

    #[test]
    fn previews_fold_refuses_over_cap_sets_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let png = |seed: u8, size: usize| {
            let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
            data.resize(size.max(8), seed);
            Attachment::preview_bytes("page.png".into(), &data).unwrap()
        };
        let previews: Vec<Attachment> = (0..3).map(|index| png(index, 3 * 1024 * 1024)).collect();
        // Two 3 MiB pages fit the 8 MiB combined cap; the third does not.
        assert!(previews_fit(dir.path(), &BTreeMap::new(), &previews[..2]).is_ok());
        let refused = previews_fit(dir.path(), &BTreeMap::new(), &previews).unwrap_err();
        assert!(refused.message.contains("combined limit"), "{refused:?}");
        // Identical pages fold to one staged snapshot, never a refusal.
        let duplicate = png(7, 1024);
        assert!(previews_fit(dir.path(), &BTreeMap::new(), &[duplicate.clone(), duplicate]).is_ok());
    }

    #[test]
    fn renders_fixture_pdf_pages_when_pdftoppm_exists() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("input.pdf");
        std::fs::write(&pdf, pdf_bytes(2)).unwrap();
        match render_pdf_pages(&pdf, dir.path(), 1, 25) {
            Ok(pages) => {
                assert_eq!(pages.len(), 2, "{pages:?}");
                assert_eq!((pages[0].0, pages[1].0), (1, 2));
                for (_, path) in &pages {
                    let data = std::fs::read(path).unwrap();
                    assert!(data.starts_with(b"\x89PNG\r\n\x1a\n"), "{path:?}");
                }
            }
            Err(error) => {
                // No poppler on this host: the honest 5028, never a fake page.
                assert_eq!(error.code, 5028, "{error:?}");
            }
        }
    }
}
