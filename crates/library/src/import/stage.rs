//! Brings the persona, notes and skills of a reviewed profile into Mercury. Files are copied only
//! where the Mercury profile has nothing of its own, and skills wait in a managed-skill review, so
//! nothing imported is used before the operator accepts it.
use super::*;
use mercury_engine::managed_skills::{FileEdit, Operation, ReviewSummary, SkillAction, Store};
use std::io::Write as _;

/// What happened to one kept persona, note or skill.
pub(super) enum Staged {
    /// Copied into the Mercury profile, or already there unchanged.
    Copied(PreviewItem),
    /// Waiting in a managed-skill review; it is used once that review is accepted.
    Review(PreviewItem, ReviewSummary),
    /// A paused routine in Mercury, by its id.
    Routine(PreviewItem, String),
    /// Not brought over; the item's reason says what the operator should do.
    Pending(PreviewItem),
}

impl Library {
    pub(super) fn stage_profile_files(
        &self,
        root: &Path,
        preview: &ImportPreview,
    ) -> Result<Vec<Staged>> {
        let mut staged = vec![];
        for item in preview
            .items
            .iter()
            .filter(|item| item.disposition != Disposition::Skip)
        {
            staged.push(match item.kind {
                PreviewKind::Persona | PreviewKind::Memory => self.copy_profile_file(root, item)?,
                PreviewKind::Skill => self.propose_skill(root, item)?,
                _ => continue,
            });
        }
        staged.extend(self.stage_routines(root, preview)?);
        staged.extend(self.stage_settings(root, preview)?);
        Ok(staged)
    }

    /// Copy one profile-relative file unless Mercury already holds different text there.
    fn copy_profile_file(&self, root: &Path, item: &PreviewItem) -> Result<Staged> {
        let relative = item
            .origin
            .strip_prefix("upstream:file:")
            .context("A copied file in the preview has no path")?;
        let source = root.join(relative);
        ensure!(
            !fs::symlink_metadata(&source)?.file_type().is_symlink(),
            "{relative} is a link and is not copied"
        );
        let bytes = fs::read(&source).with_context(|| format!("Could not read {relative}"))?;
        let target = self.root().join(relative);
        match fs::read(&target) {
            Ok(existing) if existing == bytes => return Ok(Staged::Copied(item.clone())),
            Ok(existing) if !String::from_utf8_lossy(&existing).trim().is_empty() => {
                return Ok(Staged::Pending(PreviewItem {
                    reason: format!(
                        "This Mercury profile already has its own {relative}; compare the two and merge them by hand"
                    ),
                    ..item.clone()
                }));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Could not read the Mercury profile's {relative}"));
            }
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file =
            tempfile::NamedTempFile::new_in(target.parent().context("Missing parent directory")?)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(&target)
            .with_context(|| format!("Could not write {relative}"))?;
        Ok(Staged::Copied(item.clone()))
    }

    /// Stage one skill folder as a managed-skill review. The same folder proposed again returns
    /// its first review instead of a second one.
    fn propose_skill(&self, root: &Path, item: &PreviewItem) -> Result<Staged> {
        let relative = item
            .origin
            .strip_prefix("upstream:skill:")
            .context("A skill in the preview has no folder")?;
        let pending = |reason: String| {
            Ok(Staged::Pending(PreviewItem {
                reason,
                ..item.clone()
            }))
        };
        let name = relative.rsplit('/').next().unwrap_or(relative).to_owned();
        let files = match skill_files(&root.join(relative)) {
            Ok(files) => files,
            Err(error) => return pending(format!("Not staged: {error:#}")),
        };
        let store = Store::new(self.root());
        if let Ok(existing) = store.read_snapshot(&name) {
            return if existing.files == files {
                Ok(Staged::Copied(item.clone()))
            } else {
                pending(format!(
                    "Mercury already has a skill named {name}; compare the two and edit it by hand"
                ))
            };
        }
        let operation = Operation {
            name: name.clone(),
            action: SkillAction::Create,
            expected_revision: None,
            files: files
                .into_iter()
                .map(|(path, content)| FileEdit::Put { path, content })
                .collect(),
        };
        let key =
            hex_digest(format!("hermes-profile-import\0{}\0{relative}", root.display()).as_bytes());
        let fingerprint = hex_digest(&serde_json::to_vec(&operation)?);
        match store.propose_command(&key, &fingerprint, vec![operation]) {
            Ok(review) => Ok(Staged::Review(item.clone(), review)),
            Err(error) => pending(format!("Not staged: {error:#}")),
        }
    }
}

/// The text files of a skill folder, keyed by their `/`-joined path inside it.
fn skill_files(folder: &Path) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![(folder.to_path_buf(), 0)];
    while let Some((directory, depth)) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() && depth < 4 {
                pending.push((entry.path(), depth + 1));
            } else if kind.is_file() {
                let path = entry.path();
                let key = path
                    .strip_prefix(folder)?
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                ensure!(files.len() < 64, "the skill has more than 64 files");
                ensure!(
                    entry.metadata()?.len() <= 64 * 1024,
                    "{key} is larger than 64 KiB"
                );
                let text = String::from_utf8(fs::read(&path)?)
                    .map_err(|_| anyhow::anyhow!("{key} is not text"))?;
                files.insert(key, text);
            }
        }
    }
    Ok(files)
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in ring::digest::digest(&ring::digest::SHA256, bytes).as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests;
