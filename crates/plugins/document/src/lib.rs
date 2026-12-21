//! Local page rendering only. The host chooses the input, validates and stages the pages.
use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

fn renderer() -> Option<PathBuf> {
    let program = format!("pdftoppm{}", env::consts::EXE_SUFFIX);
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&program))
        .find(|path| path.is_file())
}

/// Render one extra page to detect overflow. Never return a silently truncated PDF.
pub async fn pages(pdf: &[u8], limit: usize, byte_budget: usize) -> Result<Vec<Vec<u8>>> {
    render(renderer().as_deref(), pdf, limit, byte_budget).await
}

async fn render(
    program: Option<&Path>,
    pdf: &[u8],
    limit: usize,
    byte_budget: usize,
) -> Result<Vec<Vec<u8>>> {
    let program = program.context("PDF rendering needs Poppler's pdftoppm on PATH")?;
    ensure!(pdf.starts_with(b"%PDF-"), "Select a PDF document");
    ensure!(limit > 0, "No attachment slots remain");
    let last = limit.checked_add(1).context("Invalid PDF page limit")?;
    let out = tempfile::tempdir()?;
    let mut input = tempfile::tempfile()?;
    input.write_all(pdf)?;
    input.rewind()?;
    let mut command = tokio::process::Command::new(program);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let mut job = command
        .current_dir(out.path())
        .args([
            "-png",
            "-scale-to",
            "1400",
            "-l",
            &last.to_string(),
            "-",
            "page",
        ])
        .stdin(input)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start pdftoppm")?;
    let Ok(status) = tokio::time::timeout(Duration::from_secs(20), job.wait()).await else {
        job.kill().await?;
        anyhow::bail!("PDF rendering timed out");
    };
    ensure!(status?.success(), "Could not render PDF pages");
    collect(out.path(), limit, byte_budget)
}

fn collect(dir: &Path, limit: usize, mut budget: usize) -> Result<Vec<Vec<u8>>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        ensure!(entry.file_type()?.is_file(), "Unexpected PDF output");
        let name = entry.file_name();
        let number = name
            .to_str()
            .and_then(|name| name.strip_prefix("page-"))
            .and_then(|name| name.strip_suffix(".png"))
            .and_then(|number| number.parse::<usize>().ok())
            .context("Invalid page name")?;
        paths.push((number, entry.path()));
        ensure!(
            paths.len() <= limit,
            "PDF exceeds the remaining {limit} attachment slots"
        );
    }
    ensure!(!paths.is_empty(), "The PDF yielded no pages");
    paths.sort_by_key(|(number, _)| *number);
    let mut pages = Vec::new();
    for (number, path) in paths {
        ensure!(number == pages.len() + 1, "Incomplete PDF page sequence");
        let size = usize::try_from(fs::metadata(&path)?.len())?;
        budget = budget
            .checked_sub(size)
            .context("Rendered PDF exceeds the attachment budget")?;
        let bytes = fs::read(path)?;
        ensure!(
            bytes.len() == size && bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "Invalid page image"
        );
        pages.push(bytes);
    }
    Ok(pages)
}

#[cfg(test)]
mod tests;
