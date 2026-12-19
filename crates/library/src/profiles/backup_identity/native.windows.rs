use super::optional_path;
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo,
    GetFileInformationByHandleEx,
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(in super::super) struct FileIdentity {
    volume: u64,
    id: [u8; 16],
}

impl From<FILE_ID_INFO> for FileIdentity {
    fn from(info: FILE_ID_INFO) -> Self {
        Self { volume: info.VolumeSerialNumber, id: info.FileId.Identifier }
    }
}

pub(super) struct ProtectedFile {
    pub(super) identity: FileIdentity,
    // On Windows, keep the handle alive for as long as we depend on the ID.
    _file: File,
}

pub(in super::super) struct Candidate {
    file: File,
    identity: FileIdentity,
}

impl Candidate {
    pub(in super::super) fn as_file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(in super::super) fn hardlink_key(&self, metadata: &fs::Metadata) -> io::Result<Option<FileIdentity>> {
        let _ = metadata; // Stable std metadata does not expose the Windows link count.
        let mut info = FILE_STANDARD_INFO::default();
        // SAFETY: the live file handle and the writable buffer match FileStandardInfo.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.file.as_raw_handle(),
                FileStandardInfo,
                (&raw mut info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((info.NumberOfLinks > 1).then_some(self.identity))
    }
}

pub(super) fn open_candidate(
    path: &Path,
    is_protected: impl Fn(FileIdentity) -> bool,
) -> io::Result<Option<Candidate>> {
    let file = File::open(path)?;
    let identity = windows_identity(&file)?;
    Ok((!is_protected(identity)).then_some(Candidate { file, identity }))
}

pub(super) fn protected_file(path: &Path) -> io::Result<Option<ProtectedFile>> {
    let Some(file) = optional_path(File::options().access_mode(FILE_READ_ATTRIBUTES).open(path))?
    else {
        return Ok(None);
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidData, "not a regular file"));
    }
    Ok(Some(ProtectedFile { identity: windows_identity(&file)?, _file: file }))
}

/// Keep the directory handle open while an outstanding request depends on
/// its full volume and file ID. The default Windows sharing permits rename.
pub(crate) fn open_backup_directory(root: &Path) -> io::Result<(File, String)> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)?;
    if !file.metadata()?.is_dir() {
        return Err(io::Error::new(ErrorKind::InvalidData, "not a backup directory"));
    }
    let identity = windows_identity(&file)?;
    let stamp = format!("{}-{:032x}", identity.volume, u128::from_le_bytes(identity.id));
    Ok((file, stamp))
}

fn windows_identity(file: &File) -> io::Result<FileIdentity> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the live file handle and the writable buffer match FileIdInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        // The legacy 64-bit index cannot distinguish all ReFS files. If a filesystem cannot
        // supply a full ID, fail rather than guess whether the file should be archived.
        return Err(io::Error::last_os_error());
    }
    Ok(FileIdentity::from(info))
}

#[cfg(test)]
mod tests {
    use super::super::ProtectedFiles;
    use super::*;

    #[test]
    fn windows_file_identity_uses_all_file_id_and_volume_bits() {
        let mut base = FILE_ID_INFO { VolumeSerialNumber: 7, ..Default::default() };
        base.FileId.Identifier[0] = 42;
        let mut other_file = base;
        other_file.FileId.Identifier[15] = 1;
        let mut other_volume = base;
        other_volume.VolumeSerialNumber ^= 1 << 63;

        assert_ne!(FileIdentity::from(base), FileIdentity::from(other_file));
        assert_ne!(FileIdentity::from(base), FileIdentity::from(other_volume));
    }

    #[test]
    fn windows_protected_files_and_hardlinks_are_identified_by_file_id() {
        let root = tempfile::tempdir().unwrap();
        let protected_path = root.path().join("protected.txt");
        let protected_alias = root.path().join("protected-alias.txt");
        let ordinary_path = root.path().join("ordinary.txt");
        let ordinary_alias = root.path().join("ordinary-alias.txt");
        let single_path = root.path().join("single.txt");

        fs::write(&protected_path, b"live database").unwrap();
        fs::hard_link(&protected_path, &protected_alias).unwrap();
        fs::write(&ordinary_path, b"user data").unwrap();
        fs::hard_link(&ordinary_path, &ordinary_alias).unwrap();
        fs::write(&single_path, b"single link").unwrap();

        let protected = ProtectedFiles::load([protected_path.clone()]).unwrap();
        assert!(protected.open_candidate(&protected_path).unwrap().is_none());
        assert!(protected.open_candidate(&protected_alias).unwrap().is_none());

        let mut linked = protected.open_candidate(&ordinary_alias).unwrap()
            .expect("an unrelated hard link must remain eligible for the archive");
        let linked_metadata = linked.as_file_mut().metadata().unwrap();
        assert_eq!(
            linked.hardlink_key(&linked_metadata).unwrap(),
            Some(linked.identity),
            "an ordinary file with multiple links must expose its file identity",
        );

        let mut single = protected.open_candidate(&single_path).unwrap()
            .expect("an independent file must remain eligible for the archive");
        let single_metadata = single.as_file_mut().metadata().unwrap();
        assert_eq!(single.hardlink_key(&single_metadata).unwrap(), None);

        let identity = windows_identity(&File::open(&protected_path).unwrap()).unwrap();
        let alias_identity = windows_identity(&File::open(&protected_alias).unwrap()).unwrap();
        let ordinary_identity = windows_identity(&File::open(&ordinary_path).unwrap()).unwrap();
        assert_eq!(identity, alias_identity, "hard links share the same Windows file ID");
        assert_ne!(identity, ordinary_identity, "independent files have different Windows file IDs");
    }
}
