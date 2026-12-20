//! Optional stock document plugin. Core owns attachment limits, staging,
//! cleanup, credentials and provider selection; this plugin only reports
//! whether a PDF page renderer is available and renders requested pages.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Static failure text for a missing renderer.
pub const NOT_INSTALLED: &str = "pdftoppm not installed (poppler-utils package required)";

/// One rendered page: the 1-based page number and the PNG file written under
/// the caller's render directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPage {
    pub page: u32,
    pub path: PathBuf,
}

/// A render failure with a static message. Renderer output and paths never
/// reach error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderError {
    pub message: &'static str,
}

/// Whether `pdftoppm` is installed on this host. Looks up the executable in
/// `PATH` without starting a process, so discovery stays cheap and honest.
pub fn available() -> bool {
    available_in(std::env::var_os("PATH"))
}

fn available_in(path: Option<OsString>) -> bool {
    let Some(path) = path else { return false };
    let candidates: &[&str] = if cfg!(windows) {
        &["pdftoppm", "pdftoppm.exe"]
    } else {
        &["pdftoppm"]
    };
    std::env::split_paths(&path).any(|directory| {
        if directory.as_os_str().is_empty() {
            return false;
        }
        candidates
            .iter()
            .any(|name| executable(&directory.join(name)))
    })
}

fn executable(candidate: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(candidate) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// Render pages `first_page..=last_page` of `pdf` as PNG files under `dir`.
pub fn render(
    pdf: &Path,
    dir: &Path,
    first_page: u32,
    last_page: u32,
    timeout: Duration,
) -> Result<Vec<RenderedPage>, RenderError> {
    render_with(
        Path::new("pdftoppm"),
        pdf,
        dir,
        first_page,
        last_page,
        timeout,
    )
}

/// Render through `program`; tests use this to exercise a missing executable
/// without touching the host `PATH`.
fn render_with(
    program: &Path,
    pdf: &Path,
    dir: &Path,
    first_page: u32,
    last_page: u32,
    timeout: Duration,
) -> Result<Vec<RenderedPage>, RenderError> {
    let prefix = dir.join("page");
    let mut child = Command::new(program)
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
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            let message = if error.kind() == std::io::ErrorKind::NotFound {
                NOT_INSTALLED
            } else {
                "pdftoppm failed to start"
            };
            RenderError { message }
        })?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RenderError {
                        message: "pdftoppm timed out",
                    });
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RenderError {
                    message: "pdftoppm failed to render the PDF",
                });
            }
        }
    };
    if !status.success() {
        return Err(RenderError {
            message: "pdftoppm failed to render the PDF",
        });
    }
    collect_pages(dir)
}

fn collect_pages(dir: &Path) -> Result<Vec<RenderedPage>, RenderError> {
    let no_pages = || RenderError {
        message: "pdftoppm produced no pages (corrupt PDF?)",
    };
    let entries = std::fs::read_dir(dir).map_err(|_| no_pages())?;
    let mut pages = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("png") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(number) = stem.strip_prefix("page-") else {
            continue;
        };
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(page) = number.parse::<u32>() else {
            continue;
        };
        pages.push(RenderedPage { page, path });
    }
    pages.sort_by(|left, right| {
        left.page
            .cmp(&right.page)
            .then_with(|| left.path.cmp(&right.path))
    });
    if pages.is_empty() {
        return Err(no_pages());
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    static PATH_LOCK: Mutex<()> = Mutex::new(());

    fn path_lock() -> MutexGuard<'static, ()> {
        PATH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!(
                "mercury-pdf-plugin-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&base).unwrap();
            Self(base)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_pdf(pages: u32) -> Vec<u8> {
        // Minimal uncompressed multi-page PDF: one text page per marker, with a
        // reconstructed xref that `pdftoppm` tolerates.
        let mut body = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        let object = |number: u32, content: &str, body: &mut String, offsets: &mut Vec<u32>| {
            offsets.push(body.len() as u32);
            body.push_str(&format!("{number} 0 obj\n{content}\nendobj\n"));
        };
        object(
            1,
            "<< /Type /Catalog /Pages 2 0 R >>",
            &mut body,
            &mut offsets,
        );
        let kids: Vec<String> = (0..pages)
            .map(|index| format!("{} 0 R", 3 + index * 2))
            .collect();
        object(
            2,
            &format!(
                "<< /Type /Pages /Kids [{}] /Count {pages} >>",
                kids.join(" ")
            ),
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
                &format!(
                    "<< /Length {} >>\nstream\n{stream}\nendstream",
                    stream.len()
                ),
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
    fn available_reports_what_the_host_path_lookup_finds() {
        let _path = path_lock();
        let previous = std::env::var_os("PATH");
        // SAFETY: every test in this crate serializes PATH access with PATH_LOCK.
        unsafe { std::env::set_var("PATH", "") };
        assert!(!available());
        let dir = TempDir::new();
        let name = if cfg!(windows) {
            "pdftoppm.exe"
        } else {
            "pdftoppm"
        };
        let candidate = dir.path().join(name);
        std::fs::write(&candidate, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // SAFETY: every test in this crate serializes PATH access with PATH_LOCK.
        unsafe { std::env::set_var("PATH", dir.path()) };
        assert!(available());
        match previous {
            Some(value) => {
                // SAFETY: every test in this crate serializes PATH access with PATH_LOCK.
                unsafe { std::env::set_var("PATH", value) };
            }
            None => {
                // SAFETY: every test in this crate serializes PATH access with PATH_LOCK.
                unsafe { std::env::remove_var("PATH") };
            }
        }
    }

    #[test]
    fn availability_requires_an_executable_in_a_nonempty_path() {
        let _path = path_lock();
        assert!(!available_in(None));
        assert!(!available_in(Some(OsString::new())));
        let dir = TempDir::new();
        let path = Some(dir.path().as_os_str().to_owned());
        assert!(!available_in(path.clone()));
        let name = if cfg!(windows) {
            "pdftoppm.exe"
        } else {
            "pdftoppm"
        };
        let candidate = dir.path().join(name);
        std::fs::write(&candidate, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(
                !available_in(path.clone()),
                "a plain file is not executable"
            );
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(available_in(path));
        let directory_named_like_renderer = TempDir::new();
        std::fs::create_dir(directory_named_like_renderer.path().join(name)).unwrap();
        let directory_path = Some(directory_named_like_renderer.path().as_os_str().to_owned());
        assert!(!available_in(directory_path));
    }

    #[test]
    fn a_missing_renderer_reports_its_static_message() {
        let _path = path_lock();
        let dir = TempDir::new();
        let pdf = dir.path().join("input.pdf");
        std::fs::write(&pdf, fixture_pdf(1)).unwrap();
        let error = render_with(
            &dir.path().join("missing-pdftoppm"),
            &pdf,
            dir.path(),
            1,
            1,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(error.message, NOT_INSTALLED);
    }

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn renderer_failures_and_timeouts_keep_static_messages() {
        let _path = path_lock();
        let dir = TempDir::new();
        let pdf = dir.path().join("input.pdf");
        std::fs::write(&pdf, fixture_pdf(1)).unwrap();
        let failing = script(dir.path(), "fail", "exit 1");
        let error =
            render_with(&failing, &pdf, dir.path(), 1, 1, Duration::from_secs(5)).unwrap_err();
        assert_eq!(error.message, "pdftoppm failed to render the PDF");
        let silent = script(dir.path(), "silent", "exit 0");
        let error =
            render_with(&silent, &pdf, dir.path(), 1, 1, Duration::from_secs(5)).unwrap_err();
        assert_eq!(error.message, "pdftoppm produced no pages (corrupt PDF?)");
        let slow = script(dir.path(), "slow", "exec sleep 5");
        let started = Instant::now();
        let error =
            render_with(&slow, &pdf, dir.path(), 1, 1, Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.message, "pdftoppm timed out");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn renderer_success_within_timeout_is_not_cut_short() {
        let _path = path_lock();
        let dir = TempDir::new();
        let pdf = dir.path().join("input.pdf");
        std::fs::write(&pdf, fixture_pdf(1)).unwrap();
        let output = TempDir::new();
        let fake = script(
            dir.path(),
            "slow-success",
            "for last; do :; done\nprefix=$last\nsleep 0.05\nprintf '\\211PNG\\r\\n\\032\\n' > \"${prefix}-1.png\"",
        );
        let pages = render_with(&fake, &pdf, output.path(), 1, 1, Duration::from_secs(5)).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].page, 1);
    }

    #[cfg(unix)]
    #[test]
    fn rendered_pages_are_sorted_numerically_and_ignore_other_files() {
        let _path = path_lock();
        let dir = TempDir::new();
        let pdf = dir.path().join("input.pdf");
        std::fs::write(&pdf, fixture_pdf(1)).unwrap();
        let output = TempDir::new();
        let fake = script(
            dir.path(),
            "fake",
            "for last; do :; done\nprefix=$last\nprintf '\\211PNG\\r\\n\\032\\n' > \"${prefix}-10.png\"\nprintf '\\211PNG\\r\\n\\032\\n' > \"${prefix}-2.png\"\nprintf '\\211PNG\\r\\n\\032\\n' > \"${prefix}-+2.png\"\nprintf 'x' > \"${prefix}-extra.png\"\nprintf 'x' > \"${prefix%/*}/notes.txt\"",
        );
        let pages = render_with(&fake, &pdf, output.path(), 1, 25, Duration::from_secs(5)).unwrap();
        let page_numbers: Vec<u32> = pages.iter().map(|page| page.page).collect();
        assert_eq!(page_numbers, [2, 10]);
    }

    #[test]
    fn renders_fixture_pdf_pages_when_the_renderer_is_available() {
        let _path = path_lock();
        let dir = TempDir::new();
        let pdf = dir.path().join("input.pdf");
        std::fs::write(&pdf, fixture_pdf(2)).unwrap();
        let output = TempDir::new();
        if !available() {
            let error = render(&pdf, output.path(), 1, 25, Duration::from_secs(120)).unwrap_err();
            assert_eq!(error.message, NOT_INSTALLED);
            return;
        }
        let pages = render(&pdf, output.path(), 1, 25, Duration::from_secs(120)).unwrap();
        assert_eq!(pages.len(), 2, "{pages:?}");
        assert_eq!((pages[0].page, pages[1].page), (1, 2));
        for page in &pages {
            let data = std::fs::read(&page.path).unwrap();
            assert!(data.starts_with(b"\x89PNG\r\n\x1a\n"), "{:?}", page.path);
        }
    }
}
