//! Read-only accounting for the managed chat files of one local profile.
//! Use file lengths, never load a transcript or an attachment to weigh it.
use super::Library;
use anyhow::{Result, ensure};
use cap_std::{
    ambient_authority,
    fs::{Dir, Metadata},
};
use std::{
    ffi::OsStr,
    io::ErrorKind,
    time::{Duration, SystemTime},
};

#[cfg(test)]
mod tests;

const ENTRY_LIMIT: usize = 100_000;
const DEPTH_LIMIT: usize = 24;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The gateway only expires direct, regular files of this name and age in uploads/.
/// Fetch the timestamp lazily so staging a file never stats unrelated uploads.
pub fn expired_web_upload(
    name: &OsStr,
    now: SystemTime,
    modified: impl FnOnce() -> std::io::Result<SystemTime>,
) -> std::io::Result<bool> {
    Ok(name.as_encoded_bytes().starts_with(b"web-")
        && now
            .duration_since(modified()?)
            .is_ok_and(|age| age > RETENTION))
}

/// Logical file sizes count each named file once, including hard links.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageTally {
    pub files: u64,
    pub bytes: u64,
}

impl StorageTally {
    fn include(&mut self, bytes: u64) {
        self.files = self.files.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileStorage {
    pub database: StorageTally,
    pub attachments: StorageTally,
    pub ledgers: StorageTally,
    pub session_files: StorageTally,
    pub gateway_views: StorageTally,
    pub uploads: StorageTally,
    /// Already included in uploads.
    pub expired_uploads: StorageTally,
    /// Links, inaccessible files or directories and traversal limits make this
    /// a lower bound. Unmanaged locations, e.g. workspaces, are out of scope.
    pub partial: bool,
}

impl ProfileStorage {
    pub fn total(&self) -> StorageTally {
        [
            self.database,
            self.attachments,
            self.ledgers,
            self.session_files,
            self.gateway_views,
            self.uploads,
        ]
        .into_iter()
        .fold(StorageTally::default(), |sum, item| StorageTally {
            files: sum.files.saturating_add(item.files),
            bytes: sum.bytes.saturating_add(item.bytes),
        })
    }
}

impl Library {
    /// Measure a bounded snapshot. No per-file names leave the scanner.
    pub fn storage_usage(&self) -> Result<ProfileStorage> {
        let root = self.root();
        Self::refuse_incomplete_deletion(root)?;
        mercury_engine::profile_home::ensure_live(root, self.identity())?;
        ensure!(
            std::fs::canonicalize(root)? == root,
            "Profile location changed"
        );
        let dir = Dir::open_ambient_dir(root, ambient_authority())?;
        let report = scan(&dir, SystemTime::now(), ENTRY_LIMIT);
        mercury_engine::profile_home::ensure_live(root, self.identity())?;
        Ok(report)
    }
}

#[derive(Clone, Copy)]
enum Area {
    Sessions,
    Chat,
    Attachments,
    Gateway,
    Uploads,
    SessionUploads,
    GovernedContext,
}

fn scan(root: &Dir, now: SystemTime, budget: usize) -> ProfileStorage {
    let mut scan = Scan {
        report: ProfileStorage::default(),
        now,
        remaining: budget,
    };
    // Never enumerate the profile root, other named profiles or project folders.
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let name = format!("{}{suffix}", mercury_engine::db::FILE);
        if let Some(meta) = scan.root_entry(root.symlink_metadata(&name), Metadata::is_file) {
            scan.report.database.include(meta.len());
        }
    }
    for (name, area) in [
        ("sessions", Area::Sessions),
        ("gateway-views", Area::Gateway),
        ("uploads", Area::Uploads),
    ] {
        if scan
            .root_entry(root.symlink_metadata(name), Metadata::is_dir)
            .is_some()
        {
            scan.descend(root, name.as_ref(), area, 1);
        }
    }
    scan.report
}

fn link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        if reparse_point(meta.file_attributes()) {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

#[cfg(any(windows, test))]
fn reparse_point(attributes: u32) -> bool {
    #[cfg(windows)]
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    // Exercise the same bit test on hosts without the Windows SDK.
    #[cfg(not(windows))]
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

struct Scan {
    report: ProfileStorage,
    now: SystemTime,
    remaining: usize,
}

impl Scan {
    // A managed path may not exist yet. A link, unexpected file type or
    // failed inspection means we cannot report the total as complete.
    fn root_entry(
        &mut self,
        result: std::io::Result<Metadata>,
        expected: fn(&Metadata) -> bool,
    ) -> Option<Metadata> {
        match result {
            Ok(meta) if !link(&meta) && expected(&meta) => Some(meta),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            _ => {
                self.report.partial = true;
                None
            }
        }
    }

    fn descend(&mut self, parent: &Dir, name: &OsStr, area: Area, depth: usize) {
        if depth > DEPTH_LIMIT {
            self.report.partial = true;
            return;
        }
        // The name can be replaced after symlink_metadata. Bind the no-follow
        // check to the open itself, including at the managed roots.
        let Ok(dir) = parent.try_clone().and_then(|handle| {
            cap_primitives::fs::open_dir_nofollow(&handle.into_std_file(), name.as_ref())
                .map(Dir::from_std_file)
        }) else {
            self.report.partial = true;
            return;
        };
        let Ok(entries) = dir.entries() else {
            self.report.partial = true;
            return;
        };
        for entry in entries {
            if self.remaining == 0 {
                self.report.partial = true;
                break;
            }
            self.remaining -= 1;
            let Ok(entry) = entry else {
                self.report.partial = true;
                continue;
            };
            let name = entry.file_name();
            let Ok(meta) = dir.symlink_metadata(&name) else {
                self.report.partial = true;
                continue;
            };
            if link(&meta) {
                self.report.partial = true;
            } else if meta.is_file() {
                self.file(area, &name, &meta);
            } else if meta.is_dir() {
                if name.eq_ignore_ascii_case(OsStr::new("workspace")) {
                    continue;
                }
                let child = match area {
                    Area::Sessions => Area::Chat,
                    Area::Chat if name == "attachments" => Area::Attachments,
                    Area::Chat if name == "uploads" => Area::SessionUploads,
                    Area::Chat if name == "governed-memory-context" => Area::GovernedContext,
                    Area::Chat | Area::Uploads => continue,
                    Area::Attachments
                    | Area::Gateway
                    | Area::SessionUploads
                    | Area::GovernedContext => area,
                };
                self.descend(&dir, &name, child, depth + 1);
            } else {
                self.report.partial = true;
            }
        }
    }

    fn file(&mut self, area: Area, name: &OsStr, meta: &Metadata) {
        let report = &mut self.report;
        let bytes = meta.len();
        match area {
            Area::Sessions => {}
            Area::Chat if name == "usage.jsonl" => report.ledgers.include(bytes),
            Area::Chat | Area::GovernedContext => report.session_files.include(bytes),
            Area::SessionUploads => report.uploads.include(bytes),
            Area::Attachments => report.attachments.include(bytes),
            Area::Gateway => report.gateway_views.include(bytes),
            Area::Uploads => {
                report.uploads.include(bytes);
                match expired_web_upload(name, self.now, || Ok(meta.modified()?.into_std())) {
                    Ok(true) => report.expired_uploads.include(bytes),
                    Ok(false) => {}
                    Err(_) => report.partial = true,
                }
            }
        }
    }
}
