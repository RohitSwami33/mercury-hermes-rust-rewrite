//! Native upgrades never open the new catalog until every profile validates.
use super::{canonical_profile_id, discover, profile_id, try_local_owner_lock};
use anyhow::{Context, Result, ensure};
use mercury_engine::{
    db,
    native_root::{backup, pending, populated, resolve},
};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    time::Duration,
};

/// Commands inspecting or controlling an owner must not drain it as a side effect.
pub(super) fn existing_dir() -> Result<PathBuf> {
    let (new, old) = resolve()?;
    if let Some(old) = old {
        ensure!(
            !populated(&new)? && !pending(&old).try_exists()?,
            "Select an explicit data directory or finish the profile upgrade"
        );
        return Ok(old);
    }
    Ok(new)
}

pub async fn default_dir() -> Result<PathBuf> {
    let (new, old) = resolve()?;
    if let Some(old) = old {
        migrate(&old, &new).await.with_context(|| {
            format!("Could not migrate {} to {}. Close earlier app instances and retry", old.display(), new.display())
        })?;
    }
    Ok(new)
}

fn check_regular(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), "Invalid file {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn lock(path: &Path) -> Result<File> {
    check_regular(path)?;
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    file.try_lock().with_context(|| format!("{} is in use", path.display()))?;
    Ok(file)
}

fn profiles(root: &Path) -> Result<Vec<PathBuf>> {
    let mut homes = vec![PathBuf::new()];
    let registry = root.join("profiles");
    if registry.try_exists()? {
        ensure!(registry.symlink_metadata()?.is_dir(), "Invalid profile registry");
        for entry in fs::read_dir(registry)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                let name = entry.file_name().into_string().map_err(|_| anyhow::anyhow!("Invalid profile name"))?;
                ensure!(
                    mercury_library::profiles::valid_name(&name),
                    "Unfinished profile operation in profiles/{name}"
                );
                homes.push(Path::new("profiles").join(name));
            }
        }
    }
    homes.sort();
    Ok(homes)
}

// Only a matching source/destination pair can finish an interrupted publish.
const RECEIPT: &str = ".mercury-upgrade.json";

fn receipt(home: &Path, old: &Path, new: &Path) -> Result<uuid::Uuid> {
    let path = home.join(RECEIPT);
    check_regular(&path)?;
    let (from, to, id): (PathBuf, PathBuf, String) = serde_json::from_reader(File::open(path)?)?;
    ensure!(from == old && to == new, "Unexpected native migration paths");
    Ok(uuid::Uuid::parse_str(&id)?)
}

fn mark_source(old: &Path, new: &Path) -> Result<()> {
    let path = old.join(RECEIPT);
    if path.try_exists()? {
        receipt(old, old, new)?;
    } else {
        let file = tempfile::NamedTempFile::new_in(old)?;
        serde_json::to_writer(file.as_file(), &(old, new, uuid::Uuid::new_v4().to_string()))?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
    }
    Ok(())
}

// Joining an empty component adds a trailing separator, changing the Windows
// verbatim path hashed by the control pipe.
fn home_at(root: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() { root.to_owned() } else { root.join(relative) }
}

fn validate_copy(source: &Path, home: &Path) -> Result<()> {
    for name in [mercury_engine::profile_home::IDENTITY_FILE, db::FILE, "library.json", "library.lock"] {
        check_regular(&home.join(name))?;
    }
    ensure!(
        mercury_engine::profile_home::identity(home)? == mercury_engine::profile_home::identity(source)?,
        "Profile identity changed during migration"
    );
    // Opening a catalog can create an empty database. Check for missing inputs first.
    let database = home.join(db::FILE);
    if source.join(db::FILE).try_exists()? || database.try_exists()? {
        // SQLite can initialize a truncated file as a new database on Windows.
        let mut file = File::open(&database)?;
        let mut header = [0; 100];
        std::io::Read::read_exact(&mut file, &mut header).context("Truncated chat database")?;
        ensure!(header.starts_with(b"SQLite format 3\0"), "Invalid chat database at {}", home.display());
    }
    ensure!(
        !source.join("library.json").try_exists()? || home.join("library.json").try_exists()?,
        "Missing legacy catalog at {}",
        home.display()
    );
    mercury_library::Library::validate_staged_catalog(home)?;
    if let Some(db) = db::open_existing(home)? {
        let status: String = db.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        ensure!(status == "ok", "Invalid chat database at {}", source.display());
    }
    Ok(())
}

fn verify_publish(pending: &Path, old: &Path, new: &Path) -> Result<()> {
    ensure!(receipt(pending, old, new)? == receipt(new, old, new)?, "Conflicting upgrade receipts");
    let target = new
        .parent()
        .context("Missing data directory parent")?
        .canonicalize()?
        .join(new.file_name().context("Missing data directory")?);
    let homes = profiles(pending)?;
    ensure!(homes == profiles(new)?, "Published profiles differ from the source");
    for relative in homes {
        let home = home_at(new, &relative);
        let expected = home_at(&target, &relative);
        ensure!(profile_id(&home)? == canonical_profile_id(&expected)?, "Unexpected published profile identity");
        check_regular(&home.join("gateway-owner.lock"))?;
        let _owner = try_local_owner_lock(&home)?.context("Published profile in use")?;
        validate_copy(&home_at(pending, &relative), &home)?;
        if let Some(plugin) = crate::stock_plugins::memory_plugin() {
            plugin.registered_capture_owner(&home, None)?;
        }
    }
    Ok(())
}

async fn migrate(old: &Path, new: &Path) -> Result<()> {
    let pending = pending(old);
    let backup = backup(old);
    let _upgrade = lock(&old.with_file_name(".mercury-upgrade.lock"))?;
    // Windows requires the owner handles closed during both directory moves.
    // A crash between moves leaves the complete source at the pending name.
    let recovering = pending.try_exists()?;
    let source = if recovering {
        ensure!(
            populated(&pending)? && !backup.try_exists()? && !populated(old)?,
            "Conflicting migration recovery folders"
        );
        if populated(new)? {
            verify_publish(&pending, old, new)?;
            fs::rename(&pending, &backup)?;
            return Ok(());
        }
        receipt(&pending, old, new)?;
        // A live status reporter may have recreated its lease directory at the old path.
        // Resume directly from pending without replacing that directory.
        pending.canonicalize()?
    } else {
        if !populated(old)? {
            return Ok(());
        }
        old.canonicalize()?
    };
    ensure!(!populated(new)?, "Both native data directories contain data. Select one with MERCURY_DATA_DIR");
    ensure!(!backup.try_exists()?, "Previous upgrade backup exists at {}", backup.display());
    let original = source.with_file_name(old.file_name().context("Missing original directory")?);
    let parent = new.parent().context("Missing data directory parent")?;
    fs::create_dir_all(parent)?;
    let target = parent.canonicalize()?.join(new.file_name().context("Invalid data directory")?);
    ensure!(!target.starts_with(&source), "Overlapping application roots");
    let homes = profiles(&source)?;
    for relative in &homes {
        let home = home_at(&source, relative);
        if home.join("mercury-handoff.lock").try_exists()? {
            drop(lock(&home.join("mercury-handoff.lock"))?);
        }
        if let Some(owner) = discover(&home).await? {
            ensure!(owner.is_native(), "A stock gateway owns {}", home.display());
            owner.drain(Duration::from_secs(30)).await?;
        }
    }
    let mut locks = vec![lock(&source.join("profiles.lock"))?];
    ensure!(profiles(&source)? == homes, "Profiles changed during gateway drain");
    if source.join("profiles").is_dir() {
        for name in [".gateway-profile-renames.lock", ".reliquary-legacy-renames.lock"] {
            locks.push(lock(&source.join("profiles").join(name))?);
        }
    }
    for relative in &homes {
        let home = home_at(&source, relative);
        locks.push(lock(&home.join("mercury-handoff.lock"))?);
        check_regular(&home.join("gateway-owner.lock"))?;
        locks.push(try_local_owner_lock(&home)?.context("A gateway is still running")?);
        locks.push(lock(&home.join("library.lock"))?);
    }
    let stage = tempfile::Builder::new().prefix(".mercury-upgrade-").tempdir_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o700))?;
    }
    let staged = stage.path().canonicalize()?;
    if !recovering {
        mark_source(old, new)?;
    }
    let mut files = Vec::new();
    plan_copy(&source, &mut locks, &homes, Path::new(""), &mut files)?;
    // Hold all session and worker leases before copying any database pages.
    for relative in files {
        let path = source.join(&relative);
        let out = staged.join(&relative);
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            fs::create_dir(&out)?;
            continue;
        }
        ensure!(meta.is_file(), "Unexpected file type at {}", path.display());
        ensure!(fs::copy(&path, &out)? == meta.len(), "Incomplete copy of {}", path.display());
        if !meta.permissions().readonly() {
            OpenOptions::new().write(true).open(&out)?.sync_all()?;
        }
        let digest =
            |file: &Path| -> Result<_> { Ok(blake3::Hasher::new().update_reader(File::open(file)?)?.finalize()) };
        ensure!(digest(&path)? == digest(&out)?, "Copy verification failed for {}", path.display());
    }
    for relative in &homes {
        let home = home_at(&staged, relative);
        let from = home_at(&original, relative);
        let to = home_at(&target, relative);
        let _owner = try_local_owner_lock(&home)?.context("Staged profile in use")?;
        validate_copy(&home_at(&source, relative), &home)?;
        mercury_library::profiles::relocate_projection(&home, &from, &to)?;
        #[cfg(feature = "reliquary")]
        mercury_reliquary_plugin::relocate_native_profile(&home, &from, &to)?;
        #[cfg(not(feature = "reliquary"))]
        ensure!(
            !home.join("plugin-data/reliquary-storage.json").try_exists()? && !home.join("reliquary").try_exists()?,
            "Use a build with Reliquary to upgrade this installation"
        );
    }
    if new.try_exists()? {
        fs::remove_dir(new)?;
    } // empty only
    #[cfg(windows)]
    drop(locks);
    if !recovering {
        fs::rename(old, &pending)?;
    }
    ensure!(!populated(old)?, "The previous app restarted during migration");
    if let Err(error) = fs::rename(&staged, new) {
        if !recovering {
            fs::rename(&pending, old).context("Source preserved in the pending upgrade directory")?;
        }
        return Err(error.into());
    }
    verify_publish(&pending, old, new)?;
    fs::rename(pending, backup)?;
    Ok(())
}

fn plan_copy(
    source: &Path,
    locks: &mut Vec<File>,
    homes: &[PathBuf],
    relative: &Path,
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    let is_home = |dir: &Path| homes.iter().any(|home| home == dir);
    let profile = is_home(relative);
    let under_home = |dir: &Path, name: &str| dir.ends_with(name) && dir.parent().is_some_and(is_home);
    let store = Path::new("plugin-data/reliquary_store");
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let item = relative.join(&name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files.push(item.clone());
            plan_copy(&path, locks, homes, &item, files)?;
            continue;
        }
        let name = name.to_str().unwrap_or_default();
        if profile && matches!(name, "gateway.sock" | "gateway.sock.path") {
            continue;
        }
        ensure!(kind.is_file(), "Cannot migrate link or special file {}", path.display());
        // Locked files cannot be copied on Windows. These coordination files
        // carry no persistent data and get recreated by the next owner.
        if profile && matches!(name, "gateway-owner.lock" | "library.lock" | "mercury-handoff.lock")
            || relative.as_os_str().is_empty() && name == "profiles.lock"
            || relative == Path::new("profiles")
                && matches!(name, ".gateway-profile-renames.lock" | ".reliquary-legacy-renames.lock")
        {
            ensure!(entry.metadata()?.len() == 0, "Unexpected state in {}", path.display());
            continue;
        }
        if name == "session.lock" && relative.parent().is_some_and(|p| under_home(p, "sessions"))
            || matches!(name, ".runner.lock" | ".jobs.lock") && under_home(relative, "cron")
            || name == "service.lock" && (under_home(relative, "reliquary") || relative.parent() == Some(store))
            || name == ".profiles.lock" && relative == store
            || relative == Path::new("status-report-leases")
        {
            locks.push(lock(&path)?);
            ensure!(entry.metadata()?.len() == 0, "Unexpected state in {}", path.display());
            continue;
        }
        files.push(item);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migration_only_drains_native_control_endpoints() -> Result<()> {
        use super::super::{read_line, send_line, transport};
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("earlier");
        let new = dir.path().join("new");
        fs::create_dir(&old)?;
        fs::write(old.join("connection.json"), "{}")?;
        for implementation in ["stock", "mercury"] {
            let mut listener = transport::Listener::bind(&old)?;
            let owner = try_local_owner_lock(&old)?.unwrap();
            let id = profile_id(&old)?;
            let responder = async move {
                let mut stream = listener.accept().await.unwrap();
                let request = read_line(&mut stream, 4096).await.unwrap();
                assert_eq!(request["verb"], "resolve-profile");
                send_line(
                    &mut stream,
                    &serde_json::json!({"protocol":1,"id":request["id"],"ok":true,
                        "result":{"resolve_protocol":1,"attachable":true,"endpoint":{
                            "profile_id":id,"runtime_protocol":1,"ws_protocol":crate::PROTOCOL,
                            "ticket_protocol_prefix":crate::TICKET_PREFIX,"api_origin":"http://127.0.0.1:12345",
                            "instance_id":"running-owner","authority_epoch":1, "implementation":implementation
                        }}
                    }),
                )
                .await
                .unwrap();
                if implementation == "mercury" {
                    let mut stream = listener.accept().await.unwrap();
                    let request = read_line(&mut stream, 4096).await.unwrap();
                    assert_eq!(request["verb"], "rust.drain");
                    assert_eq!(request["params"]["profile_id"], id);
                    send_line(
                        &mut stream,
                        &serde_json::json!({"protocol":1,"id":request["id"],
                        "ok":true,"result":{"remaining_ms":0}}),
                    )
                    .await
                    .unwrap();
                }
                drop(owner);
                Ok(())
            };
            let result =
                tokio::time::timeout(Duration::from_secs(15), async { tokio::try_join!(migrate(&old, &new), responder) })
                    .await?;
            if implementation == "stock" {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("stock gateway"), "{error:#}");
                assert!(!new.exists());
                assert!(old.join("connection.json").is_file());
            } else {
                result?;
                assert!(new.join("connection.json").is_file());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn upgrade_retries_between_directory_moves_and_keeps_the_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("earlier");
        let new = dir.path().join("new");
        let profile = old.join("profiles/work");
        fs::create_dir_all(&profile)?;
        fs::write(old.join("connection.json"), "{}")?;
        fs::write(profile.join("SOUL.md"), "work")?;
        fs::create_dir(profile.join("project"))?;
        fs::write(profile.join("project/gateway.sock"), "user file")?;
        let id = mercury_engine::profile_home::ensure_identity(&profile)?;
        drop(db::open(&profile)?);
        let previous = profile_id(&profile)?;
        mark_source(&old, &new)?;
        fs::rename(&old, pending(&old))?;
        migrate(&old, &new).await?;
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(backup(&old).join("connection.json"))?, "{}");
        let moved = new.join("profiles/work");
        assert_eq!(fs::read_to_string(moved.join("SOUL.md"))?, "work");
        assert_eq!(fs::read_to_string(moved.join("project/gateway.sock"))?, "user file");
        assert_ne!(previous, profile_id(&moved)?);
        assert_eq!(mercury_engine::profile_home::identity(&moved)?, Some(id));
        assert!(db::open_current_read_only(&moved)?.is_some());
        assert!(try_local_owner_lock(&moved)?.is_some());
        fs::rename(backup(&old), pending(&old))?;
        let proof = fs::read(new.join(RECEIPT))?;
        let mismatch = serde_json::to_vec(&(&old, &new, uuid::Uuid::new_v4().to_string()))?;
        fs::write(new.join(RECEIPT), mismatch)?;
        assert!(migrate(&old, &new).await.is_err());
        assert!(pending(&old).is_dir());
        fs::write(new.join(RECEIPT), "{}")?;
        assert!(migrate(&old, &new).await.is_err());
        assert!(pending(&old).is_dir());
        fs::write(new.join(RECEIPT), proof)?;
        migrate(&old, &new).await?;
        assert!(backup(&old).is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn valid_receipts_do_not_retire_a_damaged_or_replaced_profile() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("earlier");
        let new = dir.path().join("new");
        let profile = old.join("profiles/work");
        fs::create_dir_all(&profile)?;
        mercury_engine::profile_home::write_identity(&profile)?;
        drop(db::open(&profile)?);
        let catalog = r#"{"version":1,"projects":[],"sessions":[]}"#;
        fs::write(old.join("library.json"), catalog)?;
        migrate(&old, &new).await?;
        let pending = pending(&old);
        fs::rename(backup(&old), &pending)?;
        fs::remove_file(new.join("library.json"))?;
        assert!(migrate(&old, &new).await.is_err());
        fs::write(new.join("library.json"), "{")?;
        assert!(migrate(&old, &new).await.is_err());
        fs::write(new.join("library.json"), catalog)?;
        let moved = new.join("profiles/work");
        let identity = mercury_engine::profile_home::IDENTITY_FILE;
        mercury_engine::profile_home::write_identity(&moved)?;
        assert!(migrate(&old, &new).await.is_err());
        fs::copy(pending.join("profiles/work").join(identity), moved.join(identity))?;

        let database = moved.join(db::FILE);
        fs::rename(&database, dir.path().join("saved.db"))?;
        assert!(migrate(&old, &new).await.is_err());
        assert!(!database.try_exists()?, "Recovery must not initialize an empty catalog");
        fs::write(&database, b"corrupt")?;
        assert!(migrate(&old, &new).await.is_err());
        assert_eq!(fs::read(&database)?, b"corrupt");
        assert!(pending.join("profiles/work").join(db::FILE).is_file());
        assert!(!backup(&old).try_exists()?);
        fs::remove_file(&database)?;
        fs::rename(dir.path().join("saved.db"), database)?;
        migrate(&old, &new).await?;
        assert!(backup(&old).is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn migration_locks_only_profile_workers_and_preserves_workspace_lookalikes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("earlier");
        let new = dir.path().join("new");
        let locks = [
            "sessions/chat/session.lock",
            "profiles/work/sessions/chat/session.lock",
            "cron/.runner.lock",
            "profiles/work/cron/.jobs.lock",
            "profiles/work/reliquary/service.lock",
            "plugin-data/reliquary_store/.profiles.lock",
            "plugin-data/reliquary_store/work/service.lock",
        ];
        let workspace = Path::new("profiles/work/sessions/chat/workspace");
        for name in locks {
            let path = old.join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            let busy = lock(&path)?;
            let error = migrate(&old, &new).await.unwrap_err();
            assert!(error.to_string().contains("in use"), "{error:#}");
            assert!(!new.try_exists()?);
            drop(busy);
            fs::remove_file(&path)?;
            let user_file = old.join(workspace).join(name);
            fs::create_dir_all(user_file.parent().unwrap())?;
            fs::write(user_file, "user content")?;
        }
        fs::remove_dir(old.join("profiles/work/reliquary"))?;
        migrate(&old, &new).await?;
        for name in locks {
            assert_eq!(fs::read_to_string(new.join(workspace).join(name))?, "user content");
        }
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_upgrade_preserves_recreated_reporter_leases() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("earlier");
        let new = dir.path().join("new");
        fs::create_dir(&old)?;
        fs::write(old.join("SOUL.md"), "original")?;
        mark_source(&old, &new)?;
        fs::rename(&old, pending(&old))?;
        let leases = old.join("status-report-leases");
        fs::create_dir_all(&leases)?;
        let lease = leases.join("reporter");
        let _reporter = lock(&lease)?;
        migrate(&old, &new).await?;
        assert!(lease.is_file());
        assert!(lock(&lease).is_err());
        assert_eq!(fs::read_to_string(new.join("SOUL.md"))?, "original");
        assert_eq!(fs::read_to_string(backup(&old).join("SOUL.md"))?, "original");
        assert!(!pending(&old).exists());
        Ok(())
    }

    #[tokio::test]
    async fn conflicts_busy_profiles_and_invalid_databases_do_not_publish() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("earlier");
        let new = dir.path().join("new");
        let profile = old.join("profiles/work");
        fs::create_dir_all(&profile)?;
        fs::create_dir(&new)?;
        fs::write(new.join("keep"), "new")?;
        assert!(migrate(&old, &new).await.is_err());
        assert_eq!(fs::read_to_string(new.join("keep"))?, "new");
        fs::remove_file(new.join("keep"))?;
        let owner = try_local_owner_lock(&profile)?.unwrap();
        assert!(migrate(&old, &new).await.is_err());
        drop(owner);
        fs::write(old.join("library.json"), "{")?;
        assert!(migrate(&old, &new).await.is_err());
        fs::remove_file(old.join("library.json"))?;
        fs::write(old.join(db::FILE), "broken")?;
        assert!(migrate(&old, &new).await.is_err());
        assert_eq!(fs::read_to_string(old.join(db::FILE))?, "broken");
        assert!(!populated(&new)?);
        assert!(!pending(&old).exists());
        Ok(())
    }
}
