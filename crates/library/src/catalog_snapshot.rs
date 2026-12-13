//! Read several catalog views together without repeating database and folder checks.
use super::*;
use std::collections::HashMap;

/// A point-in-time view of validated catalog metadata. It holds no filesystem or
/// database lock. Take a new snapshot on refresh and use the library for mutations.
pub struct CatalogSnapshot {
    library: Library,
    catalog: Catalog,
}

impl Library {
    pub fn catalog_snapshot(&self) -> Result<CatalogSnapshot> {
        // This is the read-only path. Move the decoded records out of the
        // callback before the lock is released, avoiding a second catalog copy.
        let catalog = self.with_catalog(false, |catalog| Ok(std::mem::take(catalog)))?;
        Ok(CatalogSnapshot {
            library: self.clone(),
            catalog,
        })
    }
}

impl CatalogSnapshot {
    pub fn root(&self) -> &Path {
        self.library.root()
    }

    pub fn projects(&self) -> &[Project] {
        &self.catalog.projects
    }

    pub fn selected_project(&self) -> Option<&Project> {
        let id = self.catalog.selected_project.as_deref()?;
        self.catalog
            .projects
            .iter()
            .find(|project| project.id == id)
    }

    /// Direct lookups include roster chats, just as Library::session does.
    pub fn session(&self, id: &str) -> Option<SessionSummary> {
        let record = self
            .catalog
            .sessions
            .iter()
            .find(|record| record.id == id)?;
        Some(self.library.summary(record))
    }

    pub fn active_session(&self) -> Option<SessionSummary> {
        self.session(self.catalog.active_session.as_deref()?)
    }

    /// Stop at the first match without building or sorting summaries.
    pub fn has_sessions(&self, query: &SessionQuery) -> Result<bool> {
        Ok(self
            .library
            .matching_sessions(&self.catalog, query)?
            .next()
            .is_some())
    }

    pub fn list_sessions(&self, query: &SessionQuery) -> Result<Vec<SessionSummary>> {
        let pin_order: HashMap<_, _> = self
            .catalog
            .pinned_order
            .iter()
            .enumerate()
            .map(|(index, id)| (id.as_str(), index))
            .collect();
        let rank = |session: &SessionSummary| {
            pin_order
                .get(session.id.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        };
        let mut sessions: Vec<_> = self
            .library
            .matching_sessions(&self.catalog, query)?
            .map(|record| self.library.summary(record))
            .collect();
        sessions.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| {
                    // The first comparison already established equal pin status.
                    if a.pinned {
                        rank(a).cmp(&rank(b))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| b.recency().cmp(a.recency()))
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(sessions)
    }
}

#[cfg(test)]
std::thread_local! {
    pub(super) static CATALOG_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;
