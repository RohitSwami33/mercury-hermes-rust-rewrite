//! Earlier revisions of a managed skill's files, and rolling a skill back to one.
//!
//! Approving a change to a skill's files keeps a copy of the files before and after it. A
//! revision that changes only the skill's state, such as protecting it, keeps no copy: it holds
//! the files of the latest copy before it. A rollback is an ordinary edit proposal, so it waits
//! for review like any other change.
//!
//! Each copy is recorded with a digest, and a rollback reads a copy back only while that digest
//! still matches it. A stored document that decodes can still hold different text, so decoding
//! alone would propose files nobody approved. A copy recorded before digests were kept has none,
//! and stays unverifiable: writing one now would certify bytes nothing has compared with the
//! files the skill really held.
use super::{FileEdit, Operation, ReviewSummary, SkillAction, Store, validate_name};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

/// The digest recorded with a copy of a skill's files.
///
/// It covers the skill's name and the revision as well as the stored bytes, each length-prefixed
/// so no two field sets share a digest. A digest over the bytes alone would still certify a copy
/// substituted from another revision, or from another skill that reused a name.
fn revision_digest(name: &str, revision: &str, files: &str) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [name, revision, files] {
        digest.update(&(part.len() as u64).to_le_bytes());
        digest.update(part.as_bytes());
    }
    digest.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Keep a copy of the files `name` holds at `revision`, with the digest that proves it is that
/// copy. An existing copy is kept as it is.
pub(super) fn keep_files(
    change: &Transaction<'_>,
    name: &str,
    revision: u64,
    files: &BTreeMap<String, String>,
) -> Result<()> {
    let revision = revision.to_string();
    let kept = serde_json::to_string(files)?;
    let recorded = change.execute(
        "INSERT OR IGNORE INTO skill_revision_files (name, revision, files) VALUES (?1, ?2, ?3)",
        params![name, revision, kept],
    )?;
    // A copy that was already there was recorded before digests were kept. Computing one over the
    // bytes it holds now would certify whatever damage it carries.
    if recorded == 0 {
        return Ok(());
    }
    change.execute(
        "INSERT INTO skill_revision_integrity (name, revision, digest) VALUES (?1, ?2, ?3)",
        params![name, revision, revision_digest(name, &revision, &kept)],
    )?;
    Ok(())
}

/// The files `name` held at `revision`, if a copy from then or before it is kept and that copy is
/// the one recorded there.
fn files_at(
    db: &Connection,
    name: &str,
    revision: u64,
) -> Result<Option<BTreeMap<String, String>>> {
    let kept: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT kept.revision, kept.files, integrity.digest
             FROM skill_revision_files kept
             LEFT JOIN skill_revision_integrity integrity
                 ON integrity.name = kept.name AND integrity.revision = kept.revision
             WHERE kept.name = ?1 AND CAST(kept.revision AS INTEGER) <= ?2
             ORDER BY CAST(kept.revision AS INTEGER) DESC LIMIT 1",
            params![name, revision as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((revision, files, recorded)) = kept else {
        return Ok(None);
    };
    let recorded = recorded.with_context(|| {
        format!(
            "The copy of {name} at revision {revision} was recorded without an integrity check, so {name} cannot return to it"
        )
    })?;
    ensure!(
        recorded == revision_digest(name, &revision, &files),
        "The copy of {name} at revision {revision} no longer holds the files recorded there"
    );
    serde_json::from_str(&files)
        .with_context(|| format!("The copy of {name} at revision {revision} is damaged"))
        .map(Some)
}

impl Store {
    /// Propose returning the active skill `name` to the files it held at an earlier `revision`.
    /// Nothing changes until the review is approved, and approval fails if the skill has changed
    /// since.
    pub fn propose_rollback(&self, name: &str, revision: u64) -> Result<ReviewSummary> {
        validate_name(name)?;
        let operation = self.read_library(|library, db| {
            let skill = library.skill(name, false)?;
            ensure!(
                revision < skill.revision,
                "Choose a revision of {name} before its current revision {}",
                skill.revision
            );
            let earlier = match db {
                Some(db) => files_at(db, name, revision)?,
                None => None,
            }
            .with_context(|| format!("No copy of {name} at revision {revision} is kept"))?;
            let mut files: Vec<FileEdit> = earlier
                .iter()
                .filter(|(path, content)| skill.files.get(*path) != Some(*content))
                .map(|(path, content)| FileEdit::Put {
                    path: path.clone(),
                    content: content.clone(),
                })
                .collect();
            files.extend(
                skill
                    .files
                    .keys()
                    .filter(|path| !earlier.contains_key(*path))
                    .map(|path| FileEdit::Remove { path: path.clone() }),
            );
            ensure!(
                !files.is_empty(),
                "{name} already holds the files of revision {revision}"
            );
            Ok(Operation {
                name: name.to_owned(),
                action: SkillAction::Edit,
                expected_revision: Some(skill.revision),
                files,
            })
        })?;
        self.propose(vec![operation])
    }
}

#[cfg(test)]
mod tests;
