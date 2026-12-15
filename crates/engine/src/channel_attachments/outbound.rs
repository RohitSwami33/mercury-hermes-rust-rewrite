//! An assistant's file reference is a request, never authorization to share it.
//! Keep the lookup, policy and bounded read together. Only the checked bytes
//! are handed to the connection's attachment store.
use super::ChannelAttachments;
use crate::{MAX_ATTACHMENT_BYTES, checkpoint, privacy};
use anyhow::{Context, Result, ensure};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions, OpenOptionsExt},
};
use std::{
    fs::{self, File},
    io::Read,
    path::{Component, Path},
    time::SystemTime,
};

mod ignore;
#[cfg(test)]
mod tests;

impl ChannelAttachments {
    /// Snapshot one outbound messaging file. All failure modes deliberately
    /// collapse to a single refusal without disclosing a path or local error.
    pub fn reply_snapshot(workspace: &Path, request: &str) -> Option<(String, Vec<u8>)> {
        snapshot(workspace, request, || {}).ok()
    }
}

fn snapshot(
    workspace: &Path,
    request: &str,
    after_read: impl FnOnce(),
) -> Result<(String, Vec<u8>)> {
    ensure!(!request.is_empty() && request.len() <= 4096);
    let requested = Path::new(request);
    let relative = if requested.is_absolute() {
        requested.strip_prefix(workspace).or_else(|_| {
            workspace
                .canonicalize()
                .ok()
                .and_then(|root| requested.strip_prefix(root).ok())
                .context("Outside workspace")
        })?
    } else {
        requested
    };
    let parts = relative
        .components()
        .map(|component| {
            let Component::Normal(part) = component else {
                anyhow::bail!("Invalid path");
            };
            let name = part.to_str().context("Invalid name")?;
            ensure!(allowed_name(name));
            Ok(name)
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(!parts.is_empty() && parts.len() <= 32);
    let name = *parts.last().unwrap();
    let (mut source, origin) = locate(workspace, &parts)?;
    let bytes = source.read(MAX_ATTACHMENT_BYTES)?;
    ensure!(!bytes.is_empty());
    after_read();
    ensure!(content_allowed(name, &bytes));

    // Re-evaluate ancestor identities and all ignore rules. Reopening here is
    // for identity only. No bytes from this second lookup can reach the outbox.
    let (current, parents) = locate(workspace, &parts)?;
    ensure!(parents == origin && current.stamp == source.stamp && source.unchanged()?);
    Ok((name.to_owned(), bytes))
}

fn allowed_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    !(name.starts_with('.')
        || name.ends_with(['.', ' '])
        || name.trim_start() != name
        || name.contains([':', '\\', '~'])
        || name.chars().any(char::is_control)
        || matches!(
            lower.as_str(),
            "node_modules"
                | "__pycache__"
                | "venv"
                | "thumbs.db"
                | "_netrc"
                | "auth.json"
                | "credentials.json"
                | "secrets.json"
                | "tokens.json"
                | "token.json"
                | "google_token.json"
                | "google_client_secret.json"
                | "google_oauth_pending.json"
                | "google_oauth.json"
                | "credential_pool.json"
        )
        || [
            "id_rsa",
            "id_dsa",
            "id_ecdsa",
            "id_ed25519",
            "client_secret",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || [".key", ".pem", ".p12", ".pfx", "_history", ".env"]
            .iter()
            .any(|suffix| lower.ends_with(suffix)))
}

fn content_allowed(name: &str, bytes: &[u8]) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let supported = match ext.to_ascii_lowercase().as_str() {
        "txt" | "md" | "rst" | "csv" | "tsv" | "json" | "jsonl" | "geojson" | "srt" | "vtt"
        | "ics" | "tex" | "log" | "yaml" | "yml" | "toml" => {
            !bytes.starts_with(b"#!")
                && !bytes.starts_with(b"%PDF-")
                && !bytes.contains(&0)
                && std::str::from_utf8(bytes).is_ok()
        }
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "pdf" => bytes.starts_with(b"%PDF-"),
        "wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "mp3" => {
            bytes.starts_with(b"ID3")
                || bytes.first() == Some(&0xff)
                    && bytes.get(1).is_some_and(|b| b & 0xe0 == 0xe0 && b & 6 != 0)
        }
        "ogg" | "opus" => bytes.starts_with(b"OggS"),
        "mp4" | "m4a" | "mov" => bytes.get(4..8) == Some(b"ftyp") && bytes.starts_with(&[0, 0]),
        _ => false,
    };
    supported && !privacy::contains_secret(&String::from_utf8_lossy(bytes))
}

type Identity = (u64, u64);

fn locate(workspace: &Path, parts: &[&str]) -> Result<(Source, Vec<Identity>)> {
    let root = fs::symlink_metadata(workspace)?;
    ensure!(root.is_dir());
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(root.file_attributes() & 0x400 == 0);
    }
    let mut directory = Dir::open_ambient_dir(workspace, ambient_authority())?;
    let mut ancestors = Vec::new();
    let mut rules = ignore::Rules::default();
    for (index, part) in parts.iter().enumerate() {
        let identity = checkpoint::identity(&directory)?.context("Unknown directory")?;
        #[cfg(unix)]
        if index == 0 {
            use std::os::unix::fs::MetadataExt;
            ensure!(identity == (root.dev(), root.ino()));
        }
        ancestors.push(identity);
        rules.extend(&directory, index)?;
        let last = index + 1 == parts.len();
        ensure!(!rules.ignored(&parts[..=index], !last));
        if last {
            return Ok((Source::open(&directory, part)?, ancestors));
        }
        let meta = directory.symlink_metadata(part)?;
        ensure!(meta.is_dir());
        #[cfg(windows)]
        {
            use cap_std::fs::MetadataExt;
            ensure!(meta.file_attributes() & 0x400 == 0);
        }
        directory = directory.open_dir(part)?;
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            ensure!(checkpoint::identity(&directory)? == Some((meta.dev(), meta.ino())));
        }
    }
    anyhow::bail!("Empty path")
}

#[derive(PartialEq, Eq)]
struct Stamp {
    id: Identity,
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    fn new(file: &File) -> Result<Self> {
        let meta = file.metadata()?;
        ensure!(meta.is_file());
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        let id = {
            ensure!(meta.nlink() == 1);
            (meta.dev(), meta.ino())
        };
        #[cfg(windows)]
        let id = {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::{
                Foundation::HANDLE,
                Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
            };
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: this file stays open for the entire synchronous call.
            unsafe {
                GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
            }
            ensure!(info.nNumberOfLinks == 1 && info.dwFileAttributes & 0x400 == 0);
            (
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        };
        #[cfg(not(any(unix, windows)))]
        let id = anyhow::bail!("File identity unavailable");
        Ok(Self {
            id,
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

struct Source {
    file: File,
    stamp: Stamp,
}

impl Source {
    fn open(directory: &Dir, name: &str) -> Result<Self> {
        let meta = directory.symlink_metadata(name)?;
        ensure!(meta.is_file());
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(std::ops::BitOr::bitor(libc::O_NONBLOCK, libc::O_NOFOLLOW));
        #[cfg(windows)]
        {
            use cap_std::fs::MetadataExt;
            ensure!(meta.file_attributes() & 0x400 == 0);
            // Allow readers only. No writers or replacement while staging.
            options.share_mode(1);
        }
        let file = directory.open_with(name, &options)?.into_std();
        let stamp = Stamp::new(&file)?;
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            ensure!(stamp.id == (meta.dev(), meta.ino()));
        }
        Ok(Self { file, stamp })
    }

    fn unchanged(&self) -> Result<bool> {
        Ok(Stamp::new(&self.file)? == self.stamp)
    }

    fn read(&mut self, limit: u64) -> Result<Vec<u8>> {
        ensure!(self.stamp.len <= limit);
        let mut bytes = Vec::with_capacity(self.stamp.len as usize);
        (&mut self.file)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == self.stamp.len && self.unchanged()?);
        Ok(bytes)
    }
}
