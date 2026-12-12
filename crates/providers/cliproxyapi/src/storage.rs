//! Shared catalog storage keeps provider metadata and salted key fingerprints.
use anyhow::{Result, ensure};
use fs2::FileExt;
use reqwest::Url;
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Index<T> {
    salt: [u8; 32],
    pub records: BTreeMap<String, T>,
}

impl<T> Index<T> {
    fn new() -> Result<Self> {
        let mut salt = [0; 32];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| anyhow::anyhow!("Could not initialize CLIProxyAPI catalog storage"))?;
        Ok(Self {
            salt,
            records: BTreeMap::new(),
        })
    }

    pub(super) fn fingerprint(&self, key: &str) -> String {
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &self.salt);
        hex(hmac::sign(&hmac_key, key.as_bytes()).as_ref())
    }
}

pub(super) struct Disk {
    path: PathBuf,
    lock: File,
}

impl Drop for Disk {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.lock);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn index_path(namespace: &str, root: &Url) -> Result<PathBuf> {
    #[cfg(test)]
    let base = {
        static ROOT: std::sync::LazyLock<tempfile::TempDir> =
            std::sync::LazyLock::new(|| tempfile::tempdir().expect("CLIProxyAPI test storage"));
        ROOT.path().to_path_buf()
    };
    #[cfg(not(test))]
    let base = mercury_engine::models::catalog_storage_root()?;
    let dir = base.join(namespace);
    fs::create_dir_all(&dir)?;
    ensure!(
        !fs::symlink_metadata(&dir)?.file_type().is_symlink(),
        "Invalid catalog storage"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, root.as_str().as_bytes());
    Ok(dir.join(format!("{}.json", hex(digest.as_ref()))))
}

fn regular_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "Invalid catalog storage"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) fn read_index<T: DeserializeOwned>(path: &Path) -> Result<Index<T>> {
    regular_file(path)?;
    match File::open(path) {
        Ok(file) => {
            ensure!(
                file.metadata()?.len() <= MAX_BYTES,
                "Catalog storage is too large"
            );
            Ok(serde_json::from_reader(file)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Index::new(),
        Err(error) => Err(error.into()),
    }
}

impl Disk {
    pub(super) fn open(path: PathBuf) -> Result<Self> {
        let lock = path.with_extension("lock");
        regular_file(&lock)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(lock)?;
        FileExt::try_lock_exclusive(&lock)?;
        Ok(Self { path, lock })
    }

    /// Wait briefly for a competing snapshot writer, without changing management lock admission.
    pub(super) fn open_catalog_write(path: PathBuf) -> Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let contended = fs2::lock_contended_error().raw_os_error();
        loop {
            match Self::open(path.clone()) {
                Err(error)
                    if Instant::now() < deadline
                        && error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                            error.raw_os_error() == contended
                        }) =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                result => return result,
            }
        }
    }

    pub(super) fn save<T: Serialize>(&self, index: &Index<T>) -> Result<()> {
        let bytes = serde_json::to_vec(index)?;
        ensure!(
            bytes.len() <= MAX_BYTES as usize,
            "Catalog storage is too large"
        );
        let mut file =
            tempfile::NamedTempFile::new_in(self.path.parent().expect("catalog directory"))?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }
}
