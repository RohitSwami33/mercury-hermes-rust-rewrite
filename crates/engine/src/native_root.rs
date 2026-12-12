//! Resolve native data before any caller initializes a new profile.
use anyhow::{Context, Result, ensure};
use directories::ProjectDirs;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) fn application_dir() -> Result<PathBuf> {
    Ok(ProjectDirs::from("io.github", "itsflownium", "Mercury")
        .context("Could not locate Mercury data")?
        .data_local_dir()
        .to_owned())
}

pub(crate) fn legacy_dir() -> Result<PathBuf> {
    Ok(ProjectDirs::from("org", "HermesRust", "Hermes Rust Desktop")
        .context("Could not locate earlier native data")?
        .data_local_dir()
        .to_owned())
}

pub fn backup(legacy: &Path) -> PathBuf {
    legacy.with_file_name("mercury-upgrade-backup")
}

pub fn pending(legacy: &Path) -> PathBuf {
    legacy.with_file_name("mercury-upgrade-pending")
}

pub fn populated(root: &Path) -> Result<bool> {
    match fs::symlink_metadata(root) {
        Ok(meta) => ensure!(meta.is_dir(), "Expected a regular profile directory at {}", root.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    // Mixed versions must elect a single reporter even for custom data roots.
    for entry in fs::read_dir(root)? {
        if entry?.file_name() != "status-report-leases" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The gateway owns draining and memory relocation. Other consumers must wait.
pub fn resolve() -> Result<(PathBuf, Option<PathBuf>)> {
    if let Some(path) = crate::environment::var_os("MERCURY_DATA_DIR") {
        ensure!(!path.is_empty(), "MERCURY_DATA_DIR must not be empty");
        return Ok((path.into(), None));
    }
    let root = application_dir()?;
    let old = legacy_dir()?;
    let needs_upgrade = populated(&old)? || pending(&old).try_exists()?;
    Ok((root, needs_upgrade.then_some(old)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_paths_distinguish_profiles_from_shared_leases() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("earlier");
        assert!(!populated(&old)?);
        assert_eq!(pending(&old), dir.path().join("mercury-upgrade-pending"));
        assert_eq!(backup(&old), dir.path().join("mercury-upgrade-backup"));
        fs::create_dir_all(old.join("status-report-leases"))?;
        assert!(!populated(&old)?);
        let file = old.join("SOUL.md");
        fs::write(&file, "profile")?;
        assert!(populated(&old)?);
        assert!(populated(&file).is_err());
        #[cfg(unix)]
        assert!(populated(&file.join("child")).is_err());
        Ok(())
    }

    // Exercise the real platform resolver without changing the test runner's environment.
    #[cfg(target_os = "linux")]
    #[test]
    fn pending_alone_requires_recovery() -> Result<()> {
        const CHILD: &str = "MERCURY_TEST_XDG_ROOT";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(dir);
            let old = legacy_dir()?;
            let new = application_dir()?;
            assert_eq!(new, dir.join("mercury"));
            assert_eq!(old.parent(), Some(dir.as_path()));
            assert_ne!(old, new);
            assert_eq!(resolve()?, (new.clone(), None));
            fs::create_dir(pending(&old))?;
            assert_eq!(resolve()?, (new.clone(), Some(old.clone())));
            fs::rename(pending(&old), &old)?;
            fs::write(old.join("SOUL.md"), "profile")?;
            assert_eq!(resolve()?, (new, Some(old)));
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let result = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "native_root::tests::pending_alone_requires_recovery"])
            .env(CHILD, root.path())
            .env("XDG_DATA_HOME", root.path())
            .env_remove("MERCURY_DATA_DIR")
            .env_remove(crate::environment::legacy("MERCURY_DATA_DIR").unwrap())
            .status()?;
        assert!(result.success());
        Ok(())
    }
}
