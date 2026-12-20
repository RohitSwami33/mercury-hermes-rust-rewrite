//! Prepare local storyboards and restore saved previews.
use iced::widget::image::Handle;
use mercury_engine::{Attachment, CancellationToken};
use mercury_video_plugin::Storyboard;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Request {
    pub(super) job: Uuid,
    pub(super) session: String,
    pub(super) epoch: u64,
    pub(super) draft: u64,
    pub(super) owner: u64,
    pub(super) model: String,
    pub(super) group: Option<String>,
}

pub(super) fn is_mp4(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
}

pub(super) async fn prepare(
    path: PathBuf,
    cancel: CancellationToken,
) -> anyhow::Result<Storyboard> {
    let (_, data) = tokio::task::spawn_blocking(move || Attachment::read_selected(&path)).await??;
    mercury_video_plugin::storyboard(&data, &cancel).await
}

pub(super) fn previews(directory: &Path, files: &[Attachment]) -> HashMap<String, Handle> {
    files
        .iter()
        .filter(|f| {
            f.media_type == "image/jpeg"
                && f.name.starts_with("video-")
                && f.name.ends_with("-frames-no-audio.jpg")
        })
        .filter_map(|file| {
            let bytes = file.data(directory).ok()?;
            let (w, h) = image::ImageReader::with_format(
                std::io::Cursor::new(&bytes),
                image::ImageFormat::Jpeg,
            )
            .into_dimensions()
            .ok()?;
            (w <= 1024 && h <= 864)
                .then(|| (file.content_digest().to_owned(), Handle::from_bytes(bytes)))
        })
        .collect()
}
