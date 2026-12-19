//! Explicit operator review of built-in notes. No learning plugin is required.
//! The caller verifies private profile ownership before entering this module.
use super::*;
use crate::settings::ProfileSettings;
use anyhow::{Context, bail};
use serde::Deserialize;
use std::{fs, time::UNIX_EPOCH};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List {
        target: String,
        #[serde(default)]
        offset: usize,
        limit: Option<usize>,
    },
    Add {
        target: String,
        expected_revision: String,
        content: String,
    },
    Edit {
        target: String,
        expected_revision: String,
        id: String,
        content: String,
    },
    Delete {
        target: String,
        expected_revision: String,
        id: String,
    },
}

impl Request {
    fn target(&self) -> Result<Target> {
        let name = match self {
            Self::List { target, .. }
            | Self::Add { target, .. }
            | Self::Edit { target, .. }
            | Self::Delete { target, .. } => target,
        };
        parse_target(Some(&json!(name))).map_err(tool_error)
    }
}

/// Keep the selected provider and the note switches stable while the file
/// lock is held. Reusing the settings transaction writes no settings.
pub fn manage(
    profile: &(impl crate::profile_home::ProfileTarget + ?Sized),
    native_active: bool,
    params: &Value,
) -> Result<Value> {
    let request: Request = serde_json::from_value(params.clone()).map_err(|_| {
        anyhow::anyhow!("Use list, add, edit or delete with the required note fields")
    })?;
    let target = request.target()?;
    let mut response = None;
    ProfileSettings::transact_at(profile, |home, settings| {
        let config = settings.memory_config(false, native_active);
        let enabled = match target {
            Target::Memory => config.memory_enabled,
            Target::User => config.user_profile_enabled,
        };
        if !enabled {
            ensure!(
                matches!(request, Request::List { .. }),
                "Markdown notes are disabled for this target"
            );
            response = Some(json!({"active":false,"target":target.name(),"entries":[]}));
        } else {
            let mut store = MemoryStore::with_config(&home.join("memories"), config)?;
            response = Some(locked(
                &mut store,
                target,
                request,
                settings.memory_provider_revision,
            )?);
        }
        Ok(settings.clone())
    })?;
    response.context("The note request did not finish")
}

fn digest(bytes: &[u8]) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, bytes);
    hash.as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Page {
    revision: String,
    entries: Vec<String>,
    modified_ms: Option<u64>,
}

fn note_metadata(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl Page {
    fn read(dir: &Path, target: Target, raw: &str, provider_revision: u64) -> Result<Self> {
        // Windows can report NotFound for file/child. Only a missing
        // directory or note is empty. An existing file is never a directory.
        if let Some(meta) = note_metadata(dir)? {
            ensure!(meta.is_dir(), "The note storage path is not a directory");
        }
        let name = target.filename();
        let home = dir.parent().context("The note directory has no profile")?;
        let identity = crate::profile_home::identity(home)?;
        let modified = match note_metadata(&dir.join(name))? {
            Some(meta) => Some(meta.modified()?.duration_since(UNIX_EPOCH)?),
            None => None,
        };
        let revision = digest(&serde_json::to_vec(&(
            dir.as_os_str().as_encoded_bytes(),
            identity,
            provider_revision,
            name,
            modified,
            digest(raw.as_bytes()),
        ))?);
        Ok(Self {
            revision,
            entries: note_rows(raw).map(str::to_owned).collect(),
            modified_ms: modified
                .map(|time| u64::try_from(time.as_millis()))
                .transpose()?,
        })
    }

    fn id(&self, index: usize) -> String {
        format!(
            "{index}.{}",
            digest(format!("{}/{index}", self.revision).as_bytes())
        )
    }

    fn preview(text: &str) -> String {
        crate::native_memory::redact_text(text)
            .chars()
            .take(1024)
            .collect()
    }

    fn list(&self, target: Target, offset: usize, limit: usize) -> Result<Value> {
        ensure!((1..=100).contains(&limit), "Use a note limit of 1 to 100");
        ensure!(
            offset <= self.entries.len(),
            "Note offset is past the last entry"
        );
        let entries: Vec<_> = self
            .entries
            .iter()
            .enumerate()
            .skip(offset)
            .take(limit)
            .map(|(index, text)| {
                let preview = Self::preview(text);
                json!({"id":self.id(index),"text":preview,"editable":preview == *text})
            })
            .collect();
        let end = offset + entries.len();
        Ok(
            json!({"active":true, "target":target.name(), "revision":self.revision,
            "modified_ms":self.modified_ms, "entries":entries, "total":self.entries.len(),
            "next_offset":(end < self.entries.len()).then_some(end)}),
        )
    }

    fn entry(&self, id: &str) -> Result<&str> {
        let index = id
            .split_once('.')
            .and_then(|(index, _)| index.parse::<usize>().ok())
            .context("Malformed note ID")?;
        ensure!(
            id == self.id(index),
            "Unknown note ID. List the current notes again"
        );
        self.entries
            .get(index)
            .map(String::as_str)
            .context("The note no longer exists")
    }

    fn operation(&self, request: Request, target: Target) -> Result<Vec<Operation>> {
        // The runtime store coalesces equal text when it writes. Even adding an
        // unrelated entry would silently lose a manually duplicated Markdown row.
        let mut seen = HashSet::new();
        ensure!(
            self.entries.iter().all(|row| seen.insert(row)),
            "Duplicate note. Resolve identical rows in the file before changing notes"
        );
        let (revision, args) = match request {
            Request::Add {
                expected_revision,
                content,
                ..
            } => (expected_revision, json!({"action":"add","content":content})),
            Request::Edit {
                expected_revision,
                id,
                content,
                ..
            } => {
                let old = self.entry(&id)?;
                ensure!(
                    !self.entries.iter().any(|entry| entry == content.trim()),
                    "The replacement already exists in this note store"
                );
                ensure!(
                    Self::preview(old) == old,
                    "Edit a masked or truncated note in the file directly"
                );
                (
                    expected_revision,
                    json!({"action":"patch","old_text":old,"content":content}),
                )
            }
            Request::Delete {
                expected_revision,
                id,
                ..
            } => (
                expected_revision,
                json!({"action":"remove","old_text":self.entry(&id)?}),
            ),
            Request::List { .. } => bail!("List cannot change notes"),
        };
        ensure!(
            self.revision == revision,
            "Stale note revision. List the current notes again"
        );
        if let Some(content) = args["content"].as_str() {
            ensure!(
                !content.contains(['\r', '\0']) && !content.lines().any(|line| line == "§"),
                "Enter one note without a separator or control character"
            );
        }
        let (mut operations, _) = parse_operations(&args, target).map_err(tool_error)?;
        let op = &mut operations[0];
        if op.action != Action::Add {
            op.matched_entry = Some(op.old_text.clone());
        }
        Ok(operations)
    }
}

fn locked(
    store: &mut MemoryStore,
    target: Target,
    request: Request,
    generation: u64,
) -> Result<Value> {
    let _guard = persistence::lock(&store.dir, target.filename())?;
    let raw = store.read(target)?;
    let page = Page::read(&store.dir, target, &raw, generation)?;
    if let Request::List { offset, limit, .. } = request {
        return page.list(target, offset, limit.unwrap_or(25));
    }
    let mut operations = page.operation(request, target)?;
    let applied = store.apply_locked(target, raw, &mut operations, true)?;
    ensure!(
        applied["success"] == true,
        "The note failed validation. Check the content and size limit, then list the notes again"
    );
    // A successful delete must not echo the removed value to clients or logs.
    Ok(json!({"success":true,"target":target.name(),"entry_count":applied["entry_count"]}))
}

#[cfg(test)]
mod tests;
