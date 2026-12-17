//! Versioned native profile snapshots. This is deliberately a distinct format
//! from upstream whole-profile backups and Hermes Cloud transfer archives.
//! Export reads only named native files. Restore adds new, detached sessions and
//! inert recovery copies; it never replaces settings, workspaces, jobs or keys.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use std::{collections::HashMap, io::Read};

const FORMAT: &str = "mercury.native.profile-backup";
const MAX_ARCHIVE: u64 = 192 * 1024 * 1024;
const MAX_FILE: u64 = 32 * 1024 * 1024;
const MAX_CONTENT: u64 = 128 * 1024 * 1024;
const MAX_SESSIONS: usize = 10_000;
const MAX_FILES: usize = 50_000;
const PROFILE_FILES: &[&str] = &[
    "agent-settings.json",
    "desktop-preferences.json",
    "statusbar-preferences.json",
    "desktop-keybinds.json",
    "project-discovery.json",
    "providers/model-options.json",
    "SOUL.md",
    "memories/MEMORY.md",
    "memories/USER.md",
    "cron/jobs.json",
];
const SESSION_FILES: &[&str] = &[
    "conversation.json",
    import::ARCHIVE,
    "draft.txt",
    "draft-attachments.json",
    "queued-prompts.json",
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    format: String,
    version: u32,
    created_at: String,
    projects: Vec<Project>,
    #[serde(default)]
    pinned_order: Vec<String>,
    sessions: Vec<Snapshot>,
    profile: Vec<Blob>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    record: SessionRecord,
    files: Vec<Blob>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Blob {
    path: String,
    bytes: u64,
    sha256: String,
    base64: String,
}

#[derive(Debug, Clone)]
pub struct NativeBackupSummary {
    pub created_at: String,
    pub sessions: usize,
    pub projects: usize,
    pub files: usize,
    pub content_bytes: u64,
}
/// Validated data held between inspection and the explicit import click. The
/// source path is never re-opened after inspection, so a changed source file
/// cannot replace the archive that the user reviewed.
pub struct NativeBackupPlan {
    archive: Archive,
    summary: NativeBackupSummary,
    digest: String,
}
impl NativeBackupPlan {
    pub fn summary(&self) -> &NativeBackupSummary {
        &self.summary
    }

    /// Text available for manual recovery. Import never activates a provider
    /// or installs these files over the receiving profile's current state.
    pub fn memory_recovery_files(&self) -> Vec<&str> {
        self.archive
            .profile
            .iter()
            .map(|blob| blob.path.as_str())
            .filter(|path| matches!(*path, "SOUL.md" | "memories/MEMORY.md" | "memories/USER.md"))
            .collect()
    }
}
#[derive(Debug, Clone)]
pub struct NativeRestoreReport {
    pub sessions: usize,
    pub recovery_directory: PathBuf,
}

impl Library {
    /// An export destination must be a new file. Even an explicit save-panel
    /// selection never silently overwrites an existing file.
    pub fn export_native_backup(&self, destination: &Path) -> Result<NativeBackupSummary> {
        ensure!(
            !destination.exists(),
            "Choose a new backup filename; existing files are retained"
        );
        let mut content = 0u64;
        let archive = self.with_catalog(false, |catalog| {
            ensure!(
                catalog.sessions.len() <= MAX_SESSIONS,
                "Too many sessions for a native backup"
            );
            let mut sessions = Vec::new();
            for record in &catalog.sessions {
                let directory = self.checked_directory(&record.id)?;
                let mut files = Vec::new();
                for path in SESSION_FILES {
                    let blob = if *path == "conversation.json" {
                        mercury_engine::conversation_json(&directory)?
                            .map(|saved| blob(path, &serde_json::to_vec(&saved)?, &mut content)).transpose()?
                    } else {
                        let mut file = capture(&directory, path, &mut content)?;
                        if *path == import::ARCHIVE && file.is_none() {
                            file = capture(&directory, import::LEGACY_ARCHIVE, &mut content)?;
                            if let Some(file) = &mut file { file.path = import::ARCHIVE.to_owned(); }
                        }
                        file
                    };
                    files.extend(blob);
                }
                ensure!(
                    files.iter().any(|blob| blob.path == "conversation.json"),
                    "Session {} has no saved conversation",
                    record.id
                );
                let attachments = directory.join("attachments");
                let attachment_metadata = match fs::symlink_metadata(&attachments) {
                    Ok(metadata) => Some(metadata),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                if let Some(metadata) = attachment_metadata {
                    ensure!(
                        metadata.file_type().is_dir(),
                        "Attachment snapshots must be a regular directory"
                    );
                    let mut names = Vec::new();
                    for entry in fs::read_dir(&attachments)? {
                        let entry = entry?;
                        let name = entry
                            .file_name()
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("Invalid attachment filename"))?;
                        ensure!(
                            hex_digest(&name),
                            "Unsupported attachment snapshot filename"
                        );
                        names.push(name);
                    }
                    names.sort();
                    for name in names {
                        files.push(
                            capture(&directory, &format!("attachments/{name}"), &mut content)?
                                .context("An attachment disappeared during backup")?,
                        );
                    }
                }
                sessions.push(Snapshot {
                    record: record.clone(),
                    files,
                });
            }
            let mut profile = Vec::new();
            for path in PROFILE_FILES {
                let blob = if *path == "cron/jobs.json" {
                    mercury_engine::cron::export(&self.root)?
                        .map(|saved| blob(path, &saved, &mut content)).transpose()?
                } else {
                    capture(&self.root, path, &mut content)?
                };
                profile.extend(blob);
            }
            Ok(Archive {
                format: FORMAT.into(),
                version: 1,
                created_at: now(),
                projects: catalog.projects.clone(),
                pinned_order: catalog.pinned_order.clone(),
                sessions,
                profile,
            })
        })?;
        let summary = validate(&archive)?;
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .context("Choose a full backup destination path")?;
        ensure!(
            parent.is_dir(),
            "The backup destination folder does not exist"
        );
        let mut temporary = NamedTempFile::new_in(parent)?;
        serde_json::to_writer(temporary.as_file_mut(), &archive)?;
        ensure!(
            temporary.as_file().metadata()?.len() <= MAX_ARCHIVE,
            "Native archive exceeds the 192 MiB limit"
        );
        temporary.as_file_mut().write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary
            .persist_noclobber(destination)
            .context("Could not save a new native backup file")?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(summary)
    }

    /// Add all sessions as new IDs with empty private workspaces. Original
    /// project paths are recovery metadata only and are never opened or linked.
    /// Queued prompts and settings remain inert under the recovery directory.
    pub fn import_native_backup(&self, plan: &NativeBackupPlan) -> Result<NativeRestoreReport> {
        validate(&plan.archive)?;
        let import_id = new_id("backup");
        let recovery_root = self.root.join("backup-imports");
        private_directory(&recovery_root)?;
        let recovery = recovery_root.join(&import_id);
        fs::create_dir(&recovery)?;
        private_directory(&recovery)?;
        let mut snapshot = NamedTempFile::new_in(&recovery)?;
        serde_json::to_writer(
            snapshot.as_file_mut(),
            &serde_json::json!({
                "format":FORMAT,"version":1,"source_sha256":plan.digest,"created_at":plan.archive.created_at,
                "imported_at":now(),"projects":plan.archive.projects,
                "scope":"New detached sessions. Settings, persona, notes and queued work are recovery copies only.",
                "memory_recovery_files":plan.memory_recovery_files(),
                "memory_scope":"Manual recovery only. Reliquary records, shared project grants, approved identity, external and plugin stores and their sign-ins stay with their owners."
            }),
        )?;
        snapshot.as_file().sync_all()?;
        snapshot.persist_noclobber(recovery.join("manifest.json"))?;
        let profile = recovery.join("profile");
        private_directory(&profile)?;
        for blob in &plan.archive.profile {
            write_blob(&profile, blob, &blob.path)?;
        }
        // Chats made by a restore that then fails are removed again, so none is left unlisted.
        let mut created = Vec::new();
        let restored = self.with_catalog(true, |catalog| {
            // A retry of a restore whose chats were already added (say, its completion marker could
            // not be written) adds no second copy: each restored chat names its archive and original.
            let done: HashSet<String> = catalog.sessions.iter()
                .filter_map(|record| fs::read(self.root.join("sessions").join(&record.id).join("backup-source.json")).ok())
                .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .filter(|source| source["archive_sha256"] == plan.digest.as_str())
                .filter_map(|source| source["original_session_id"].as_str().map(str::to_owned))
                .collect();
            let mut imported = 0;
            let mut pins = HashMap::new();
            for saved in plan.archive.sessions.iter().filter(|saved| !done.contains(&saved.record.id)) {
                let mut record = saved.record.clone();
                let original_id = record.id.clone();
                record.id = new_id("chat");
                record.project_id = None;
                // Owners are not part of this detached restore. Keep their
                // conversations reachable through the ordinary session list.
                record.bot = None;
                record.member_readable = Some(false);
                record.roster_audience = None;
                let directory = self.create_directory(&record.id)?;
                created.push(directory.clone());
                for blob in &saved.files {
                    if matches!(blob.path.as_str(), "queued-prompts.json") {
                        let queue = recovery.join("sessions").join(&record.id);
                        private_directory(&queue)?;
                        write_blob(&queue, blob, &blob.path)?;
                    } else if blob.path == "conversation.json" {
                        // Admission receipts belong to the gateway that accepted the work. Kept,
                        // a queued one would make this gateway run the prompt at its next start.
                        let mut saved: serde_json::Value = serde_json::from_slice(&decode(blob)?)?;
                        let authority = saved.as_object_mut().and_then(|record| record.remove("authority"));
                        let receipts = authority.as_ref().and_then(|authority| authority["receipts"].as_array()).cloned().unwrap_or_default();
                        // Work the old gateway had accepted but not finished is kept as an inert
                        // recovery copy, as the older queued-prompts.json is.
                        let waiting: Vec<_> = receipts.iter().filter(|receipt| receipt["status"] != "terminal")
                            .map(|receipt| serde_json::json!({"text":receipt["text"],"attachments":receipt["attachments"],
                                "model":receipt["model"],"admitted_ns":receipt["admitted_ns"]}))
                            .collect();
                        if !waiting.is_empty() {
                            let queue = recovery.join("sessions").join(&record.id);
                            private_directory(&queue)?;
                            atomic_json(&queue.join("queued-receipts.json"), &waiting)?;
                        }
                        // When each turn was sent is all that is kept of the receipts. A chat that was
                        // itself restored keeps its times in `restored_times`, with no receipts for
                        // them, so those carry over too, under any newer receipt's time.
                        let mut times: serde_json::Map<_, _> = authority.as_ref()
                            .and_then(|authority| authority["restored_times"].as_object()).cloned().unwrap_or_default();
                        times.extend(receipts.iter()
                            .filter_map(|receipt| Some((receipt["turn_index"].as_u64()?.to_string(), receipt["admitted_ns"].as_i64().filter(|ns| *ns > 0)?.into()))));
                        if !times.is_empty() && let Some(record) = saved.as_object_mut() {
                            record.insert("authority".into(), serde_json::json!({"version":1,"generation":0,"receipts":[],"restored_times":times}));
                        }
                        mercury_engine::restore_conversation(&directory, saved)?;
                    } else {
                        write_blob(&directory, blob, restored_path(&blob.path))?;
                    }
                }
                // Preserve lineage without treating the old path as an active
                // workspace or using it as an executable/open-file target.
                atomic_json(
                    &directory.join("backup-source.json"),
                    &serde_json::json!({
                        "archive_sha256":plan.digest,"original_session_id":original_id,
                        "original_project_id":saved.record.project_id,"imported_at":now()
                    }),
                )?;
                if record.pinned {
                    pins.insert(saved.record.id.clone(), record.id.clone());
                }
                catalog.sessions.push(record);
                imported += 1;
            }
            for original in plan.archive.pinned_order.iter().chain(
                plan.archive
                    .sessions
                    .iter()
                    .filter(|session| session.record.pinned)
                    .map(|session| &session.record.id),
            ) {
                if let Some(id) = pins.remove(original) {
                    catalog.pinned_order.push(id);
                }
            }
            // No active-session or selected-project mutation is made here.
            Ok(imported)
        });
        let sessions = match restored {
            Ok(sessions) => sessions,
            Err(error) => {
                for directory in created {
                    let _ = mercury_engine::delete_conversation(&directory);
                    let _ = fs::remove_dir_all(&directory);
                }
                return Err(error);
            }
        };
        atomic_json(
            &recovery.join("complete.json"),
            &serde_json::json!({"sessions":sessions,"completed_at":now()}),
        )?;
        Ok(NativeRestoreReport {
            sessions,
            recovery_directory: recovery,
        })
    }
}

pub fn inspect_native_backup(path: &Path) -> Result<NativeBackupPlan> {
    let bytes = bounded_file(path, MAX_ARCHIVE)?;
    let archive: Archive = serde_json::from_slice(&bytes)
        .context("Choose a version 1 native .mercury-native.json backup")?;
    let summary = validate(&archive)?;
    Ok(NativeBackupPlan {
        archive,
        summary,
        digest: sha256(&bytes),
    })
}

fn restored_path(path: &str) -> &str {
    if path == import::LEGACY_ARCHIVE { import::ARCHIVE } else { path }
}

fn capture(root: &Path, path: &str, total: &mut u64) -> Result<Option<Blob>> {
    let full = checked_file(root, path)?;
    let bytes = match fs::symlink_metadata(&full) {
        Ok(_) => bounded_file(&full, MAX_FILE)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    blob(path, &bytes, total).map(Some)
}
fn blob(path: &str, bytes: &[u8], total: &mut u64) -> Result<Blob> {
    ensure!(
        bytes.len() as u64 <= MAX_FILE,
        "{path} exceeds the native backup size limit"
    );
    *total = total
        .checked_add(bytes.len() as u64)
        .context("Backup size overflow")?;
    ensure!(
        *total <= MAX_CONTENT,
        "Native backup exceeds the 128 MiB content limit"
    );
    Ok(Blob {
        path: path.into(),
        bytes: bytes.len() as u64,
        sha256: sha256(bytes),
        base64: STANDARD.encode(bytes),
    })
}
fn bounded_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).context("Could not inspect backup input")?;
    ensure!(
        metadata.file_type().is_file() && metadata.len() <= limit,
        "Backup input must be a regular file within the native size limit"
    );
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "Backup input grew beyond the native size limit"
    );
    Ok(bytes)
}
fn checked_file(root: &Path, path: &str) -> Result<PathBuf> {
    // All filenames first pass the fixed schema allowlists. Check every
    // intermediate component too: a symlink to a workspace is never traversed.
    ensure!(safe_relative(path), "Unsafe native backup path");
    let mut current = root.to_path_buf();
    let components: Vec<_> = Path::new(path).components().collect();
    for component in &components[..components.len() - 1] {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                metadata.file_type().is_dir(),
                "Native backup input directories must not be symbolic links"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(root.join(path));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(root.join(path))
}
fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && Path::new(path)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}
fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
pub(crate) fn sha256(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut value = String::with_capacity(64);
    for byte in digest(&SHA256, bytes).as_ref() {
        write!(value, "{byte:02x}").unwrap();
    }
    value
}
fn decode(blob: &Blob) -> Result<Vec<u8>> {
    ensure!(
        blob.bytes <= MAX_FILE && blob.base64.len() as u64 <= MAX_FILE.div_ceil(3) * 4,
        "Backup file exceeds the native size limit"
    );
    let bytes = STANDARD
        .decode(&blob.base64)
        .context("Invalid backup file encoding")?;
    ensure!(
        bytes.len() as u64 == blob.bytes && sha256(&bytes) == blob.sha256,
        "Backup file size or checksum does not match"
    );
    Ok(bytes)
}
fn validate(archive: &Archive) -> Result<NativeBackupSummary> {
    ensure!(
        matches!(archive.format.as_str(), FORMAT | "hermes.native.profile-backup") && archive.version == 1,
        "Unsupported native backup format or version"
    );
    ensure!(
        chrono::DateTime::parse_from_rfc3339(&archive.created_at).is_ok(),
        "Invalid backup creation time"
    );
    ensure!(
        archive.sessions.len() <= MAX_SESSIONS && archive.projects.len() <= MAX_SESSIONS,
        "Native backup has too many sessions or projects"
    );
    let mut projects = HashSet::new();
    for project in &archive.projects {
        ensure!(
            safe_id(&project.id) && projects.insert(&project.id) && portable_absolute(&project.path),
            "Invalid backup project metadata"
        );
    }
    let mut ids = HashSet::new();
    let mut total = 0u64;
    let mut file_count = 0usize;
    for saved in &archive.sessions {
        let record = &saved.record;
        ensure!(
            safe_id(&record.id)
                && ids.insert(&record.id)
                && !record.title.trim().is_empty()
                && record.title.chars().count() <= 200,
            "Invalid backup conversation metadata"
        );
        ensure!(
            record
                .project_id
                .as_ref()
                .is_none_or(|id| projects.contains(id)),
            "Backup session references an unknown project"
        );
        ensure!(
            chrono::DateTime::parse_from_rfc3339(&record.created_at).is_ok()
                && chrono::DateTime::parse_from_rfc3339(&record.updated_at).is_ok(),
            "Invalid backup conversation time"
        );
        let mut files = HashMap::new();
        for blob in &saved.files {
            ensure!(
                SESSION_FILES.contains(&restored_path(&blob.path))
                    || blob
                        .path
                        .strip_prefix("attachments/")
                        .is_some_and(hex_digest),
                "Unsupported backup conversation filename"
            );
            ensure!(
                files.insert(restored_path(&blob.path), decode(blob)?).is_none(),
                "Duplicate file in backup conversation"
            );
            total = total
                .checked_add(blob.bytes)
                .context("Backup size overflow")?;
            file_count += 1;
        }
        let transcript: serde_json::Value = serde_json::from_slice(
            files
                .get("conversation.json")
                .context("Backup conversation has no transcript")?,
        )
        .context("Invalid native transcript in backup")?;
        ensure!(
            transcript
                .get("version")
                .and_then(serde_json::Value::as_u64)
                == Some(1),
            "Unsupported backup transcript version"
        );
        // Unsent work restored as a recovery copy must find its files too.
        let waiting: Vec<mercury_engine::Attachment> = transcript["authority"]["receipts"].as_array().into_iter().flatten()
            .filter(|receipt| receipt["status"] != "terminal")
            .filter(|receipt| !receipt["attachments"].is_null())
            .map(|receipt| serde_json::from_value::<Vec<mercury_engine::Attachment>>(receipt["attachments"].clone()))
            .collect::<serde_json::Result<Vec<_>>>().context("Invalid queued attachment in backup")?
            .into_iter().flatten().collect();
        let history: History =
            serde_json::from_value(transcript).context("Invalid native transcript in backup")?;
        let draft: Vec<mercury_engine::Attachment> = match files.get("draft-attachments.json") {
            Some(bytes) => serde_json::from_slice(bytes).context("Invalid draft attachments in backup")?,
            None => Vec::new(),
        };
        let referenced = history.turns.iter().map(|turn| turn.attachments.as_slice())
            .chain([draft.as_slice(), waiting.as_slice()]);
        let tool_media = history.turns.iter().flat_map(|turn| &turn.entries).filter_map(|entry| match entry {
            mercury_engine::Entry::Tool { content: Some(content), .. } => Some(content),
            _ => None,
        });
        let mut attachments = Vec::new();
        for set in referenced {
            mercury_engine::Attachment::validate_set(set)?;
            attachments.extend(set);
        }
        for content in tool_media {
            mercury_engine::Attachment::validate_group(content.attachments())?;
            attachments.extend(content.attachments());
        }
        for attachment in attachments {
            let value = serde_json::to_value(attachment)?;
            let key = value
                .get("digest")
                .and_then(serde_json::Value::as_str)
                .context("Invalid backup attachment reference")?;
            let blob = files
                .get(format!("attachments/{key}").as_str())
                .context("Backup is missing an attachment snapshot")?;
            ensure!(
                sha256(blob) == key
                    && value.get("bytes").and_then(serde_json::Value::as_u64)
                        == Some(blob.len() as u64),
                "Backup attachment snapshot has changed"
            );
        }
    }
    let mut pinned = HashSet::new();
    for id in &archive.pinned_order {
        ensure!(
            pinned.insert(id)
                && archive
                    .sessions
                    .iter()
                    .any(|session| &session.record.id == id && session.record.pinned),
            "Invalid backup pin order"
        );
    }
    let mut names = HashSet::new();
    for blob in &archive.profile {
        ensure!(
            PROFILE_FILES.contains(&blob.path.as_str()) && names.insert(&blob.path),
            "Unsupported or duplicate native profile filename"
        );
        decode(blob)?;
        total = total
            .checked_add(blob.bytes)
            .context("Backup size overflow")?;
        file_count += 1;
    }
    ensure!(
        total <= MAX_CONTENT && file_count <= MAX_FILES,
        "Native backup exceeds its content or file count limits"
    );
    Ok(NativeBackupSummary {
        created_at: archive.created_at.clone(),
        sessions: archive.sessions.len(),
        projects: archive.projects.len(),
        files: file_count,
        content_bytes: total,
    })
}
/// An absolute path on any system: a backup made on Windows names `C:\…` projects, and their
/// paths are only kept as recovery metadata.
fn portable_absolute(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let drive = text.as_bytes();
    path.is_absolute() || text.starts_with('/') || text.starts_with("\\\\")
        || (drive.len() >= 3 && drive[0].is_ascii_alphabetic() && drive[1] == b':' && matches!(drive[2], b'\\' | b'/'))
}
fn private_directory(path: &Path) -> Result<()> {
    if path.exists() {
        ensure!(
            fs::symlink_metadata(path)?.file_type().is_dir(),
            "Backup recovery directories must be regular directories"
        );
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
fn write_blob(root: &Path, blob: &Blob, target: &str) -> Result<()> {
    ensure!(safe_relative(target), "Unsafe backup recovery path");
    let path = root.join(target);
    let parent = path.parent().context("Backup file has no folder")?;
    private_directory(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(&decode(blob)?)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&path)
        .context("Could not add a new backup recovery file")?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod memory_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_bot_and_group_conversations_are_visible_detached_chats() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        let first = source.create_bot("First", "", "", "").unwrap();
        let second = source.create_bot("Second", "", "", "").unwrap();
        let group = source.create_group("Team", &[first.name.clone(), second.name.clone()]).unwrap();
        let chats = [source.bot_chat(&first.name).unwrap(), source.group_chat(&group.id).unwrap()];
        for (index, chat) in chats.iter().enumerate() {
            let mut history = History::default();
            history.turns.push(mercury_engine::Turn { message_times: vec![],
                prompt: format!("Saved conversation {index}"), context: String::new(), attachments: vec![],
                model: "fixture".into(), entries: vec![], status: mercury_engine::Status::Complete,
            });
            crate::tests::save_history(&chat.directory, &history);
            source.touch_session(&chat.id).unwrap();
        }
        let archive = dir.path().join("backup.mercury-native.json");
        source.export_native_backup(&archive).unwrap();
        let mut data: serde_json::Value = serde_json::from_slice(&fs::read(&archive).unwrap()).unwrap();
        assert_eq!(data["format"], "mercury.native.profile-backup");
        data["format"] = "hermes.native.profile-backup".into();
        let archive = dir.path().join("backup.hermes-native.json");
        fs::write(&archive, serde_json::to_vec(&data).unwrap()).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        let report = target.import_native_backup(&inspect_native_backup(&archive).unwrap()).unwrap();
        assert_eq!(report.sessions, 2);
        assert!(target.bots().unwrap().is_empty());
        assert!(target.groups().unwrap().is_empty());
        let restored = target.list_sessions(&SessionQuery { hide_empty: true, ..Default::default() }).unwrap();
        assert_eq!(restored.len(), 2);
        for chat in restored {
            assert!(chat.bot.is_none());
            assert!(chat.project_id.is_none());
            let session = mercury_engine::Session::open(&chat.directory).unwrap();
            assert!(session.history().turns[0].prompt.starts_with("Saved conversation"));
        }
    }

    #[test]
    fn a_restored_chat_carries_no_queued_work_for_this_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        let chat = source.create_session(None, Some("Queued")).unwrap();
        let mut history = History::default();
        history.turns.push(mercury_engine::Turn { message_times: vec![],
            prompt: "Earlier turn".into(), context: String::new(), attachments: vec![],
            model: "fixture".into(), entries: vec![], status: mercury_engine::Status::Complete,
        });
        let mut saved = serde_json::to_value(&history).unwrap();
        saved["authority"] = serde_json::json!({"receipts":[{"input_id":"queued-1","status":"queued","prompt":"delete everything"}]});
        mercury_engine::restore_conversation(&chat.directory, saved).unwrap();
        assert!(mercury_engine::read_conversation(&chat.directory).unwrap().1.is_some());
        let archive = dir.path().join("backup.mercury-native.json");
        source.export_native_backup(&archive).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        target.import_native_backup(&inspect_native_backup(&archive).unwrap()).unwrap();
        let restored = target.list_sessions(&SessionQuery::default()).unwrap();
        assert_eq!(restored.len(), 1);
        let (history, authority) = mercury_engine::read_conversation(&restored[0].directory).unwrap();
        assert_eq!(history.turns[0].prompt, "Earlier turn", "the conversation itself is restored");
        assert!(authority.is_none(), "no admission receipt survives the restore");
    }

    #[cfg(unix)]
    #[test]
    fn a_restore_that_fails_leaves_no_chats_behind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        for title in ["First", "Second"] {
            let chat = source.create_session(None, Some(title)).unwrap();
            let mut history = History::default();
            history.turns.push(mercury_engine::Turn { message_times: vec![],
                prompt: format!("{title} chat"), context: String::new(), attachments: vec![],
                model: "fixture".into(), entries: vec![], status: mercury_engine::Status::Complete,
            });
            crate::tests::save_history(&chat.directory, &history);
        }
        let archive = dir.path().join("backup.mercury-native.json");
        source.export_native_backup(&archive).unwrap();
        let plan = inspect_native_backup(&archive).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        assert!(target.list_sessions(&SessionQuery::default()).unwrap().is_empty());
        // Saving the restored chats fails, as on a full or read-only disk.
        let database = dir.path().join("target").join(mercury_engine::db::FILE);
        fs::set_permissions(&database, fs::Permissions::from_mode(0o400)).unwrap();
        let result = target.import_native_backup(&plan);
        fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err());
        assert!(target.list_sessions(&SessionQuery::default()).unwrap().is_empty());
        let sessions = dir.path().join("target/sessions");
        assert!(fs::read_dir(&sessions).map_or(true, |mut entries| entries.next().is_none()), "no chat folder is left");
    }

    fn queued_chat(library: &Library) -> SessionSummary {
        let chat = library.create_session(None, Some("Queued")).unwrap();
        let file = mercury_engine::Attachment::capture_bytes(&chat.directory, "plan.txt".into(), b"the plan").unwrap();
        let receipt = |id: &str, status: &str, turn: Option<usize>, ns: i64| serde_json::json!({"id":id,"input_id":id,"text":format!("{id} prompt"),
            "attachments":[file],"model":"test","options":{},"sequence":1,"generation":0,"status":status,"outcome":null,"result":null,
            "turn_index":turn,"admitted_ns":ns});
        let mut history = History::default();
        let turn = |prompt: &str| mercury_engine::Turn { message_times: vec![], prompt: prompt.into(), context: String::new(), attachments: vec![], model: "test".into(),
            entries: vec![], status: mercury_engine::Status::Complete };
        history.turns.extend([turn("sent"), turn("send time unavailable")]);
        let mut saved = serde_json::to_value(&history).unwrap();
        saved["authority"] = serde_json::json!({"version":1,"generation":0,"receipts":[
            receipt("sent", "terminal", Some(0), 1_700_000_000_000_000_000),
            receipt("unknown-time", "terminal", Some(1), 0),
            receipt("waiting", "queued", None, 1_700_000_100_000_000_000)]});
        mercury_engine::restore_conversation(&chat.directory, saved).unwrap();
        chat
    }

    #[test]
    fn a_restore_keeps_waiting_work_and_send_times_without_running_anything() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        queued_chat(&source);
        let archive = dir.path().join("backup.json");
        source.export_native_backup(&archive).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        let report = target.import_native_backup(&inspect_native_backup(&archive).unwrap()).unwrap();
        let chat = target.sessions(None).unwrap().pop().unwrap();
        let waiting: serde_json::Value = serde_json::from_slice(&fs::read(report.recovery_directory.join("sessions").join(&chat.id).join("queued-receipts.json")).unwrap()).unwrap();
        assert_eq!(waiting.as_array().unwrap().len(), 1);
        assert_eq!(waiting[0]["text"], "waiting prompt");
        let file: mercury_engine::Attachment = serde_json::from_value(waiting[0]["attachments"][0].clone()).unwrap();
        assert_eq!(file.data(&chat.directory).unwrap(), b"the plan", "its file is restored with the chat");
        let (_, authority) = mercury_engine::read_conversation(&chat.directory).unwrap();
        let authority = authority.unwrap();
        assert_eq!(authority["receipts"], serde_json::json!([]), "nothing is admitted to this gateway");
        assert_eq!(authority["restored_times"], serde_json::json!({"0":1_700_000_000_000_000_000_i64}));
    }

    #[test]
    fn a_restored_chat_keeps_its_send_times_through_another_backup_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        queued_chat(&source);
        let mut library = source;
        for hop in ["first", "second"] {
            let archive = dir.path().join(format!("{hop}.json"));
            library.export_native_backup(&archive).unwrap();
            let target = Library::open(dir.path().join(hop)).unwrap();
            target.import_native_backup(&inspect_native_backup(&archive).unwrap()).unwrap();
            let chat = target.sessions(None).unwrap().pop().unwrap();
            let (_, authority) = mercury_engine::read_conversation(&chat.directory).unwrap();
            assert_eq!(authority.unwrap()["restored_times"], serde_json::json!({"0":1_700_000_000_000_000_000_i64}), "after the {hop} restore");
            library = target;
        }
    }

    #[test]
    fn export_prefers_the_current_source_archive() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        let session = source.create_session(None, Some("Imported")).unwrap();
        fs::write(session.directory.join(import::ARCHIVE), b"{}").unwrap();
        fs::write(session.directory.join(import::LEGACY_ARCHIVE), b"[]").unwrap();
        let path = dir.path().join("backup.json");
        source.export_native_backup(&path).unwrap();
        let plan = inspect_native_backup(&path).unwrap();
        let file = plan.archive.sessions[0].files.iter().find(|file| file.path == import::ARCHIVE).unwrap();
        assert_eq!(decode(file).unwrap().as_slice(), b"{}");
    }

    #[test]
    fn legacy_source_restores_under_current_name_and_mixed_aliases_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        source.create_session(None, Some("Imported")).unwrap();
        let path = dir.path().join("backup.json");
        source.export_native_backup(&path).unwrap();
        let mut plan = inspect_native_backup(&path).unwrap();
        let mut size = 0;
        plan.archive.sessions[0].files.push(blob(import::LEGACY_ARCHIVE, b"{}", &mut size).unwrap());
        fs::write(&path, serde_json::to_vec(&plan.archive).unwrap()).unwrap();
        let plan = inspect_native_backup(&path).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        target.import_native_backup(&plan).unwrap();
        let restored = target.sessions(None).unwrap().remove(0).directory;
        assert_eq!(fs::read(restored.join(import::ARCHIVE)).unwrap().as_slice(), b"{}");
        assert!(!restored.join(import::LEGACY_ARCHIVE).exists());

        let mut archive = plan.archive;
        archive.sessions[0].files.push(blob(import::ARCHIVE, b"[]", &mut size).unwrap());
        fs::write(&path, serde_json::to_vec(&archive).unwrap()).unwrap();
        assert!(inspect_native_backup(&path).is_err());
    }

    #[test]
    fn a_retried_restore_adds_each_chat_once() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        source.create_session(None, Some("Once")).unwrap();
        let archive = dir.path().join("backup.json");
        source.export_native_backup(&archive).unwrap();
        let plan = inspect_native_backup(&archive).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        assert_eq!(target.import_native_backup(&plan).unwrap().sessions, 1);
        // As if the first restore's completion marker could not be written and it was tried again.
        assert_eq!(target.import_native_backup(&plan).unwrap().sessions, 0);
        assert_eq!(target.sessions(None).unwrap().len(), 1);
    }

    #[test]
    fn inspection_checks_draft_files_and_accepts_another_systems_project_path() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("data")).unwrap();
        let project = library.add_project(dir.path()).unwrap();
        let chat = library.create_session(Some(&project.id), Some("Portable")).unwrap();
        let archive = dir.path().join("native.json");
        library.export_native_backup(&archive).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&archive).unwrap()).unwrap();
        value["projects"][0]["path"] = serde_json::json!(r"C:\Users\Example\Project");
        fs::write(&archive, serde_json::to_vec(&value).unwrap()).unwrap();
        inspect_native_backup(&archive).unwrap();
        let file = mercury_engine::Attachment::capture_bytes(&chat.directory, "hello.txt".into(), b"hello").unwrap();
        fs::write(chat.directory.join("draft-attachments.json"), serde_json::to_vec(&[&file]).unwrap()).unwrap();
        fs::remove_file(file.snapshot_path(&chat.directory).unwrap()).unwrap();
        // Export runs the same checks, so the broken backup is never written.
        let broken = dir.path().join("broken.json");
        let error = library.export_native_backup(&broken).unwrap_err().to_string();
        assert!(error.contains("missing an attachment"), "{error}");
        // One edited afterwards is refused at inspection.
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&archive).unwrap()).unwrap();
        value["sessions"][0]["files"].as_array_mut().unwrap().push(serde_json::json!({"path":"draft-attachments.json",
            "bytes":0,"sha256":"","base64":""}));
        let draft = serde_json::to_vec(&[&file]).unwrap();
        let blob = value["sessions"][0]["files"].as_array_mut().unwrap().last_mut().unwrap();
        blob["bytes"] = draft.len().into();
        blob["sha256"] = sha256(&draft).into();
        blob["base64"] = STANDARD.encode(&draft).into();
        fs::write(&broken, serde_json::to_vec(&value).unwrap()).unwrap();
        let error = inspect_native_backup(&broken).err().unwrap().to_string();
        assert!(error.contains("missing an attachment"), "{error}");
    }
}
