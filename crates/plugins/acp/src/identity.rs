//! Opaque editor IDs authenticate a native session, project and transport
//! selection without storing client arguments or environment values.
use crate::mcp::Server;
use anyhow::{Context, Result, ensure};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

pub struct Identity {
    root: PathBuf,
    key: hmac::Key,
}

impl Identity {
    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let file = root.join(".acp-session-key");
        if !file.try_exists()? {
            let mut random = [0_u8; 32];
            SystemRandom::new()
                .fill(&mut random)
                .map_err(|_| anyhow::anyhow!("No secure entropy"))?;
            let mut staged = tempfile::NamedTempFile::new_in(&root)?;
            staged.write_all(&random)?;
            staged.as_file().sync_all()?;
            if let Err(error) = staged.persist_noclobber(&file) {
                ensure!(
                    error.error.kind() == ErrorKind::AlreadyExists,
                    "Could not store the editor key"
                );
            }
        }
        let meta = file.symlink_metadata()?;
        ensure!(meta.is_file() && meta.len() == 32, "Invalid editor key");
        let bytes: [u8; 32] = fs::read(file)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid editor key"))?;
        Ok(Self {
            root,
            key: hmac::Key::new(hmac::HMAC_SHA256, &bytes),
        })
    }

    fn binding(&self, native: &str, cwd: &Path, servers: &[Server]) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "acp-v1", &self.root, native, cwd, servers,
        ))?)
    }

    pub fn issue(&self, native: &str, cwd: &Path, servers: &[Server]) -> Result<String> {
        let tag = hmac::sign(&self.key, &self.binding(native, cwd, servers)?);
        Ok(format!("{native}.{}", hex::encode(tag.as_ref())))
    }

    pub fn verify<'a>(&self, session: &'a str, cwd: &Path, servers: &[Server]) -> Result<&'a str> {
        let (native, tag) = session.rsplit_once('.').context("Unknown editor session")?;
        hmac::verify(
            &self.key,
            &self.binding(native, cwd, servers)?,
            &hex::decode(tag)?,
        )
        .map_err(|_| anyhow::anyhow!("Editor binding changed"))?;
        Ok(native)
    }
}
