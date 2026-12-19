use super::optional_path;
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::Path,
};

pub(in super::super) type FileIdentity = (u64, u64);

pub(super) struct ProtectedFile {
    pub(super) identity: FileIdentity,
}

pub(in super::super) struct Candidate {
    file: File,
}

impl Candidate {
    pub(in super::super) fn as_file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(in super::super) fn hardlink_key(&self, metadata: &fs::Metadata) -> io::Result<Option<FileIdentity>> {
        Ok((metadata.nlink() > 1).then(|| unix_identity(metadata)))
    }
}

pub(super) fn open_candidate(
    path: &Path,
    is_protected: impl Fn(FileIdentity) -> bool,
) -> io::Result<Option<Candidate>> {
    // Do not open and close a protected inode on Unix: that can drop this process's
    // POSIX locks on the file, including locks held by a live SQLite connection.
    if is_protected(unix_identity(&fs::metadata(path)?)) {
        return Ok(None);
    }
    let file = File::open(path)?;
    Ok((!is_protected(unix_identity(&file.metadata()?))).then_some(Candidate { file }))
}

pub(super) fn protected_file(path: &Path) -> io::Result<Option<ProtectedFile>> {
    let Some(metadata) = optional_path(fs::metadata(path))? else { return Ok(None) };
    if !metadata.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidData, "not a regular file"));
    }
    Ok(Some(ProtectedFile { identity: unix_identity(&metadata) }))
}

pub(crate) fn open_backup_directory(root: &Path) -> io::Result<(File, String)> {
    let file = File::open(root)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() {
        return Err(io::Error::new(ErrorKind::InvalidData, "not a backup directory"));
    }
    let (device, inode) = unix_identity(&metadata);
    Ok((file, format!("{device}-{inode}")))
}

fn unix_identity(metadata: &fs::Metadata) -> FileIdentity {
    (metadata.dev(), metadata.ino())
}
