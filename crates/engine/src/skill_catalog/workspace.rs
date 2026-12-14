//! Normalize the pinned offline snapshot without rewriting the user's
//! installed documents or moving the keys used by prior review records.
use super::*;

pub const WORKSPACE_ID: &str = "official/productivity/google-workspace";
const SLUG: &str = "productivity/google-workspace";
static PREVIOUS: LazyLock<String> = LazyLock::new(|| format!("{BUILTIN_PREFIX}{SLUG}"));

/// Both IDs can appear in a saved routine, even after the catalog is updated.
pub fn workspace_ids() -> [&'static str; 2] {
    [WORKSPACE_ID, PREVIOUS.as_str()]
}

/// Recognize pre-metadata briefings only when opening a legacy job.
pub(crate) fn legacy_routine_skills(prompt: &str) -> Vec<String> {
    if workspace_ids()
        .iter()
        .any(|id| prompt.contains(&format!("catalog:{id}")))
        || prompt.contains("google-workspace skill's references/daily-brief.md")
    {
        vec![WORKSPACE_ID.to_owned()]
    } else {
        Vec::new()
    }
}

pub fn canonical(id: &str) -> &str {
    if id == PREVIOUS.as_str() {
        WORKSPACE_ID
    } else {
        id
    }
}

pub(super) fn entries(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    // Discard short rows before checking for an already migrated entry.
    rows.retain(|row| row.len() >= 5);
    let current = rows
        .iter()
        .any(|row| row.first().and_then(Value::as_str) == Some(WORKSPACE_ID));
    rows.retain_mut(|row| {
        if row.first().and_then(Value::as_str) == Some(PREVIOUS.as_str()) {
            if current {
                return false;
            }
            row[0] = json!(WORKSPACE_ID);
            row[4] = json!("optional");
            if let Some(help) = row.get_mut(7) {
                *help = json!(
                    help.as_str()
                        .unwrap_or_default()
                        .replace("/skills/bundled/", "/skills/optional/")
                );
            }
        }
        true
    });
    rows
}

pub(super) fn documents(mut docs: BTreeMap<String, String>) -> BTreeMap<String, String> {
    if let Some(doc) = docs.remove(PREVIOUS.as_str()) {
        docs.entry(WORKSPACE_ID.into()).or_insert(doc);
    }
    for name in ["meeting-action-items", "weekly-review-planning"] {
        if let Some(doc) = docs.get_mut(&format!("{BUILTIN_PREFIX}productivity/{name}")) {
            doc.push_str("\n\nGoogle Workspace is optional. Check whether google-workspace is installed and enabled before using it. If it is unavailable, use an authorized calendar connector or ask the user for the relevant notes.\n");
        }
    }
    docs
}

// A canonical catalog ID can still refer to the original installation. Keep
// that key and revision for the learning graph, even after enabling it again.
pub(super) fn storage_key<'a>(store: &Store, id: &'a str) -> &'a str {
    if id == WORKSPACE_ID && store.installed.contains_key(PREVIOUS.as_str()) {
        PREVIOUS.as_str()
    } else {
        id
    }
}

pub(super) fn document<'a>(store: &'a Store, id: &str) -> Option<&'a String> {
    store
        .installed
        .get(storage_key(store, id))
        .or_else(|| DOCUMENTS.get(id))
}

pub(super) fn conflict(store: &Store) -> bool {
    let previous = store.installed.get(PREVIOUS.as_str());
    let current = store.installed.get(WORKSPACE_ID);
    matches!((previous, current), (Some(old), Some(new)) if old != new)
}

pub(super) fn check_edit(store: &Store, id: &str) -> Result<()> {
    ensure!(
        id != WORKSPACE_ID || !conflict(store),
        "Two different copies of Google Workspace were found. Review both saved documents before enabling or removing this skill."
    );
    Ok(())
}

pub(super) fn clear_disabled(store: &mut Store, id: &str) {
    store.disabled.remove(id);
    if id == WORKSPACE_ID {
        store.disabled.remove(PREVIOUS.as_str());
    }
}

#[cfg(test)]
mod tests;
