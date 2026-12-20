use anyhow::Result;
use mercury_engine::{Attachment, MAX_ATTACHMENT_TOTAL_BYTES, MAX_ATTACHMENTS};
use std::path::PathBuf;

pub(super) async fn capture(path: PathBuf, existing: Vec<Attachment>) -> Result<super::Selection> {
    let (name, pdf) =
        tokio::task::spawn_blocking(move || Attachment::read_selected(&path)).await??;
    let slots = MAX_ATTACHMENTS.saturating_sub(existing.len());
    let budget =
        MAX_ATTACHMENT_TOTAL_BYTES.saturating_sub(existing.iter().map(Attachment::byte_len).sum());
    let pages = mercury_document_plugin::pages(&pdf, slots, budget).await?;
    let batch = pages
        .into_iter()
        .enumerate()
        .map(|(index, bytes)| {
            let file = Attachment::preview_bytes(format!("{name}.page-{}.png", index + 1), &bytes)?;
            Ok((file, bytes.into()))
        })
        .collect::<Result<_>>()?;
    Ok(super::Selection::Pages(batch))
}

/// No page is written until the owning draft accepts the full batch.
pub(super) fn admit(
    directory: &std::path::Path,
    existing: &[Attachment],
    pages: Vec<(Attachment, std::sync::Arc<[u8]>)>,
) -> Result<Vec<Attachment>> {
    Attachment::validate_group(existing.iter().chain(pages.iter().map(|(file, _)| file)))?;
    pages
        .into_iter()
        .map(|(file, bytes)| Attachment::capture_bytes(directory, file.name, &bytes))
        .collect()
}
