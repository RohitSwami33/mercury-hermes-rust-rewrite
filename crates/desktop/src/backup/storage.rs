//! An explicit background measurement of this profile's local chat storage.
use super::{Action, Library, Message, heading, semibold, text, ui};
use iced::{
    Alignment, Element, Fill, Task,
    widget::{Space, button, column, progress_bar, row},
};
use mercury_library::{ProfileStorage, StorageTally};
use std::sync::Arc;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) enum State {
    #[default]
    Idle,
    Measuring(Arc<Library>),
    Ready(Reading),
}

#[derive(Clone)]
pub(crate) struct Reading {
    request: Arc<Library>,
    report: Option<Arc<ProfileStorage>>,
    measured_at: chrono::DateTime<chrono::Local>,
}

impl State {
    fn current(&self, library: Option<&Library>) -> &Self {
        let request = match self {
            Self::Idle => return self,
            Self::Measuring(request) => request,
            Self::Ready(reading) => &reading.request,
        };
        if library.is_some_and(|live| {
            live.root() == request.root() && live.identity() == request.identity()
        }) {
            self
        } else {
            &Self::Idle
        }
    }

    pub(super) fn measure(&mut self, library: Option<Library>) -> Task<Action> {
        let Some(library) = library else {
            *self = Self::Idle;
            return Task::none();
        };
        if matches!(self.current(Some(&library)), Self::Measuring(_)) {
            return Task::none();
        }
        // A request token also distinguishes two visits to the same profile.
        let request = Arc::new(library);
        *self = Self::Measuring(request.clone());
        Task::perform(
            async move {
                let worker = request.clone();
                let report = tokio::task::spawn_blocking(move || worker.storage_usage())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(Arc::new);
                Reading {
                    request,
                    report,
                    measured_at: chrono::Local::now(),
                }
            },
            Action::StorageMeasured,
        )
    }

    pub(super) fn accept(&mut self, reading: Reading, library: Option<&Library>) {
        if let Self::Measuring(active) = self
            && Arc::ptr_eq(active, &reading.request)
        {
            *self = match self.current(library) {
                Self::Idle => Self::Idle,
                _ => Self::Ready(reading),
            };
        }
    }

    pub(super) fn view(
        &self,
        library: Option<&Library>,
        dark: bool,
        busy: bool,
    ) -> Element<'static, Message> {
        let p = ui::palette(dark);
        let current = self.current(library);
        let label = match current {
            Self::Idle => "Measure",
            Self::Measuring(_) => "Measuring…",
            Self::Ready(reading) if reading.report.is_some() => "Refresh",
            Self::Ready(_) => "Retry",
        };
        let enabled = library.is_some() && !busy && !matches!(current, Self::Measuring(_));
        let mut body = column![
            row![
                heading("files", "Local chat storage", dark),
                Space::new().width(Fill),
                button(text(label).size(12))
                    .on_press_maybe(enabled.then_some(Message::Backup(Action::MeasureStorage)))
                    .padding([7,12])
                    .style(button::secondary),
            ].align_y(Alignment::Center),
            text("Measure the files this agent keeps on this device. Workspaces and other profiles are excluded. Measuring leaves your files in place.").size(12).color(p.muted),
        ].spacing(10);
        let Self::Ready(reading) = current else {
            return body.into();
        };
        let Some(report) = &reading.report else {
            return body
                .push(
                    text("Could not measure this profile. Reopen the agent or try again.").size(12),
                )
                .into();
        };
        let total = report.total();
        let stamp = reading.measured_at.format("%b %d, %H:%M");
        body = body.push(
            row![
                text(describe(total)).size(15).font(semibold()),
                Space::new().width(Fill),
                text(format!("Measured {stamp}")).size(11).color(p.muted)
            ]
            .align_y(Alignment::Center),
        );
        if report.partial {
            body = body.push(
                text(
                    "Partial total. Some entries were linked, unreadable or beyond the scan limit.",
                )
                .size(12)
                .font(semibold()),
            );
        }
        for (label, item) in [
            ("Database and journals", report.database),
            ("Attachments", report.attachments),
            ("Usage history", report.ledgers),
            ("Drafts and other chat files", report.session_files),
            ("Saved gateway views", report.gateway_views),
            ("Staged uploads", report.uploads),
        ] {
            let share = byte_share(item, total);
            body = body.push(
                column![
                    row![
                        text(label).size(12).width(Fill),
                        text(describe(item)).size(12).color(p.muted),
                    ]
                    .spacing(8),
                    progress_bar(0.0..=1.0, share).girth(4),
                ]
                .spacing(4),
            );
        }
        if report.expired_uploads.files > 0 {
            body = body.push(text(format!(
                "Included in staged uploads · {} eligible for cleanup on the next web upload. These files are more than seven days old.",
                describe(report.expired_uploads)
            )).size(12).color(p.muted));
        }
        body.push(text("File sizes can differ from disk space used. The database also includes routines and run history.").size(11).color(p.muted)).into()
    }
}

fn byte_share(item: StorageTally, total: StorageTally) -> f32 {
    item.bytes as f32 / total.bytes.max(1) as f32
}

fn describe(item: StorageTally) -> String {
    let files = if item.files == 1 { "file" } else { "files" };
    format!("{} · {} {files}", size(item.bytes), item.files)
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        value /= 1024.0;
        if value < 1024.0 {
            return format!("{value:.1} {unit}");
        }
    }
    unreachable!("every u64 byte count fits in EiB")
}
