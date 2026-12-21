//! Durable native session lifecycle derived from official v0.23.3
//! (caafe5389) sidebar archive/pin flows. Archive is a metadata operation;
//! conversation bytes and manual archive state survive subsequent opens.
use super::*;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFilter {
    #[default]
    Active,
    Archived,
    All,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SessionQuery {
    pub project_id: Option<String>,
    pub archive: ArchiveFilter,
    pub pinned: Option<bool>,
    /// Case-insensitive title, native ID, or imported Mercury origin ID.
    pub search: String,
    /// Leave out native chats with no messages, as the original sidebar does.
    pub hide_empty: bool,
    /// Admit chats hidden by `session.set_hidden`. The default list leaves them
    /// out; their owners can still open them by id. The archived-only view always
    /// includes them, so an archived hidden chat stays recoverable.
    pub include_hidden: bool,
}

/// A search hit enriched with its current catalog metadata.
#[derive(Debug, Serialize)]
pub struct HistorySearchHit {
    #[serde(flatten)]
    pub matched: mercury_engine::history_search::Match,
    pub title: String,
    pub project_id: Option<String>,
    pub archived: bool,
}

#[derive(Debug, Serialize)]
pub struct HistorySearchPage {
    pub hits: Vec<HistorySearchHit>,
    pub next_offset: Option<usize>,
}

#[derive(Debug)]
pub struct UnknownSearchProject;

impl std::fmt::Display for UnknownSearchProject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Project is not in this profile")
    }
}
impl std::error::Error for UnknownSearchProject {}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MemoryDeletionSource {
    pub roster: Option<RosterAudience>,
    /// A gateway-owned protected source operation that must survive removal of the transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<serde_json::Value>,
}

/// A caller's last word on a chat, asked inside the catalog write that would
/// archive or remove it.
pub type DeletionGuard = dyn Fn(&SessionSummary) -> bool + Send + Sync;

/// What `Library::archive_for_deletion` found in its catalog write.
#[derive(Debug)]
pub enum DeletionArchive {
    /// The chat is gone, active, or no longer passes the caller's check.
    /// Nothing changed.
    Refused,
    /// The chat was archived already.
    Kept,
    /// This call archived the chat.
    Set(SessionSummary),
}

/// Where `Library::delete_archived_guarded` stopped.
#[derive(Debug)]
pub enum GuardedDeletion {
    /// The chat no longer passes the caller's check. Nothing changed.
    Refused,
    /// The catalog no longer lists the chat. `cleanup` is the file removal
    /// that follows the commit, which a later deletion retries.
    Committed { cleanup: Result<()> },
}

/// Whether the chat was ever bound to profile memory. One that cannot be read counts as bound.
fn has_memory_binding(directory: &Path) -> bool {
    match std::fs::read(directory.join("gateway.json")) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes).map_or(true, |saved| !saved["memory_binding"].is_null()),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

impl Library {
    /// Archive by last activity, excluding the foreground conversation and pins.
    pub fn archive_inactive(&self,days:u32,current:Option<&str>)->Result<()>{
        self.archive_inactive_ids(days, current).map(|_| ())
    }

    pub fn archive_inactive_ids(&self,days:u32,current:Option<&str>)->Result<Vec<String>>{
        ensure!(days>0 && days<=36500,"Invalid inactive session age");
        let cutoff=Utc::now()-chrono::Duration::days(i64::from(days));
        self.with_catalog(true,|catalog|{
            let mut archived = Vec::new();
            for record in &mut catalog.sessions {
                if record.archived || record.pinned || current==Some(&record.id) || catalog.active_session.as_ref()==Some(&record.id){continue}
                if chrono::DateTime::parse_from_rfc3339(&record.updated_at).is_ok_and(|stamp|stamp<cutoff){
                    let lock=OpenOptions::new().read(true).write(true).create(true).truncate(false).open(self.checked_directory(&record.id)?.join("session.lock"))?;
                    if lock.try_lock_exclusive().is_ok(){record.archived=true; archived.push(record.id.clone());}
                }
            }Ok(archived)
        })
    }

    pub fn delete_archived_if_present(&self, id: &str) -> Result<()> {
        ensure!(safe_id(id), "Invalid session identity");
        if !self.with_catalog(false, |catalog| Ok(catalog.sessions.iter().any(|s| s.id == id)))? {
            return self.finish_deletions();
        }
        self.delete_archived(id)
    }

    /// Journal removal before unlinking conversation files. User-created files
    /// in a chat's default workspace are retained outside the session directory.
    pub fn delete_archived(&self, id: &str) -> Result<()> {
        self.delete_archived_with_memory(id, None)
    }

    pub fn delete_archived_with_memory(&self, id: &str, protected: Option<serde_json::Value>) -> Result<()> {
        match self.delete_archived_guarded(id, protected, &|_| true)? {
            GuardedDeletion::Committed { cleanup } => cleanup,
            GuardedDeletion::Refused => Ok(()),
        }
    }

    /// Archive a chat for the deletion that follows, only while `eligible`
    /// holds for the stored record and the chat is not the active one. The
    /// check and the flag share one catalog write, so a chat selected or
    /// pinned a moment earlier is refused instead of losing its marker here.
    pub fn archive_for_deletion(&self, id: &str, eligible: &DeletionGuard) -> Result<DeletionArchive> {
        self.with_catalog(true, |catalog| {
            let active = catalog.active_session.as_deref() == Some(id);
            // A row whose folder cannot be read is not a missing chat.
            if catalog.unavailable.iter().any(|(_, record)| record.id == id) {
                return Err(missing_session(catalog, id));
            }
            let Some(record) = catalog.sessions.iter_mut().find(|record| record.id == id) else {
                return Ok(DeletionArchive::Refused);
            };
            if active || !eligible(&self.summary(record)) {
                return Ok(DeletionArchive::Refused);
            }
            if record.archived {
                return Ok(DeletionArchive::Kept);
            }
            record.archived = true;
            Ok(DeletionArchive::Set(self.summary(record)))
        })
    }

    /// `delete_archived_with_memory` behind a caller's check that runs inside
    /// the catalog write removing the chat. `Committed` means that write
    /// removed the row. An error means nothing was removed.
    pub fn delete_archived_guarded(&self, id: &str, protected: Option<serde_json::Value>, eligible: &DeletionGuard) -> Result<GuardedDeletion> {
        let directory=self.session_dir(id)?;
        let lock=OpenOptions::new().read(true).write(true).create(true).truncate(false).open(directory.join("session.lock"))?;
        lock.try_lock_exclusive().context("Close the conversation before deleting it")?;
        let saved = fs::read(directory.join("gateway.json")).ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        ensure!(protected.is_some() || saved.as_ref().is_none_or(|saved| saved["governed_memory"].is_null()),
            "Use the authenticated gateway to delete a conversation with a protected memory source");
        let bound = has_memory_binding(&directory);
        let roster = self.roster_audience(id)?;
        let removed = self.with_catalog(true,|catalog|{
            let record=find_session(catalog,id)?;
            if !eligible(&self.summary(record)) {
                return Ok(false);
            }
            ensure!(record.archived && catalog.active_session.as_deref()!=Some(id),"Only archived, inactive conversations can be deleted here");
            catalog.sessions.retain(|s|s.id!=id);
            catalog.pinned_order.retain(|p|p!=id);
            catalog.pending_deletion.push(id.to_owned());
            if bound || protected.is_some() {
                catalog.pending_memory_deletions.push(id.to_owned());
                if roster.is_some() || protected.is_some() {
                    catalog.memory_deletion_sources.insert(id.to_owned(), MemoryDeletionSource { roster, protected });
                }
            }
            Ok(true)
        })?;
        Ok(if removed {
            GuardedDeletion::Committed { cleanup: self.finish_deletions() }
        } else {
            GuardedDeletion::Refused
        })
    }
    /// Deletion commits leave this receipt even after session file cleanup. Reliquary recorded the
    /// copy's owner before staging it, so an interrupted copy can be removed without the chat.
    pub fn pending_memory_deletions(&self) -> Result<Vec<String>> {
        self.with_catalog(false, |catalog| Ok(catalog.pending_memory_deletions.clone()))
    }

    pub fn memory_deletion_source(&self, id: &str) -> Result<MemoryDeletionSource> {
        self.with_catalog(false, |catalog| Ok(catalog.memory_deletion_sources.get(id).cloned().unwrap_or_default()))
    }

    pub fn acknowledge_memory_deletion(&self, id: &str) -> Result<()> {
        ensure!(safe_id(id), "Invalid session identity");
        self.with_catalog(true, |catalog| {
            catalog.pending_memory_deletions.retain(|entry| entry != id);
            catalog.memory_deletion_sources.remove(id);
            Ok(())
        })
    }

    pub(crate) fn finish_deletions(&self)->Result<()> {
        if self.with_catalog(false,|c|Ok(c.pending_deletion.is_empty()))? {return Ok(());}
        self.with_catalog(true,|catalog|{
            for id in &catalog.pending_deletion {
                ensure!(safe_id(id) && !catalog.sessions.iter().any(|r|&r.id==id),"Invalid pending session removal");
                let dir=self.root.join("sessions").join(id);
                mercury_engine::delete_conversation(&dir)?;
                match fs::symlink_metadata(&dir){
                    Ok(meta)=>ensure!(meta.file_type().is_dir(),"Invalid archived session directory"),
                    Err(e) if e.kind()==std::io::ErrorKind::NotFound=>continue,
                    Err(e)=>return Err(e.into()),
                }
                let work=dir.join("workspace");
                let preserve=match fs::symlink_metadata(&work){
                    Ok(meta)=>meta.file_type().is_symlink() || !meta.file_type().is_dir() || work.read_dir()?.next().transpose()?.is_some(),
                    Err(e) if e.kind()==std::io::ErrorKind::NotFound=>false,
                    Err(e)=>return Err(e.into()),
                };
                if preserve {
                    let keep=self.root.join("retained-workspaces");
                    fs::create_dir_all(&keep)?;ensure!(fs::symlink_metadata(&keep)?.file_type().is_dir(),"Invalid retained workspaces directory");
                    fs::rename(&work,keep.join(id)).context("Could not preserve project files")?;
                }
                fs::remove_dir_all(dir)?;
            }
            catalog.pending_deletion.clear();Ok(())
        })
    }

    pub(super) fn matching_sessions<'a>(&self, catalog: &'a Catalog, query: &'a SessionQuery) -> Result<impl Iterator<Item = &'a SessionRecord>> {
        if let Some(id) = &query.project_id { ensure_project(catalog, id)?; }
        let search = query.search.trim().to_lowercase();
        Ok(catalog.sessions.iter().filter(move |session| {
            if query.project_id.as_deref().is_some_and(|id| session.project_id.as_deref() != Some(id)) { return false; }
            if matches!(query.archive, ArchiveFilter::Active) && session.archived { return false; }
            if matches!(query.archive, ArchiveFilter::Archived) && !session.archived { return false; }
            // Archived is the recovery view: a chat that is both hidden and archived would
            // otherwise be unreachable from every listing.
            if !query.include_hidden && session.hidden && !matches!(query.archive, ArchiveFilter::Archived) { return false; }
            if query.pinned.is_some_and(|pinned| session.pinned != pinned) { return false; }
            if session.bot.is_some() { return false; }
            if query.hide_empty && session.last_active.is_none() && matches!(session.source, SessionSource::Native) { return false; }
            search.is_empty() || session.title.to_lowercase().contains(&search) || session.id.to_lowercase().contains(&search)
                || matches!(&session.source, SessionSource::Upstream {session_id,..} if session_id.to_lowercase().contains(&search))
        }))
    }

    pub fn list_sessions(&self, query: &SessionQuery) -> Result<Vec<SessionSummary>> {
        self.catalog_snapshot()?.list_sessions(query)
    }

    /// The branch lineage of `id` (target first, then ancestors, then
    /// descendants) as catalog ids. A deleted ancestor stops the upward walk
    /// instead of failing the whole lookup: the missing record is skipped
    /// and nothing above it is included.
    fn lineage_ids(catalog: &Catalog, id: &str) -> Result<Vec<String>> {
        let mut lineage: Vec<String> = vec![id.to_owned()];
        let mut seen: std::collections::HashSet<String> = lineage.iter().cloned().collect();
        // Ancestors: walk the parent chain up, tolerating a missing record.
        let mut cursor = find_session(catalog, id)?.parent_id.clone();
        while let Some(parent) = cursor {
            if !seen.insert(parent.clone()) { break; }
            let Some(record) = catalog.sessions.iter().find(|record| record.id == parent) else { break; };
            lineage.push(parent);
            cursor = record.parent_id.clone();
        }
        // Descendants: breadth-first over children.
        let mut frontier = vec![id.to_owned()];
        while let Some(current) = frontier.pop() {
            for record in &catalog.sessions {
                if record.parent_id.as_deref() == Some(current.as_str()) && seen.insert(record.id.clone()) {
                    lineage.push(record.id.clone());
                    frontier.push(record.id.clone());
                }
            }
        }
        Ok(lineage)
    }

    /// The branch lineage of `id` as summaries, without changing anything.
    pub fn lineage_sessions(&self, id: &str) -> Result<Vec<SessionSummary>> {
        self.with_catalog(false, |catalog| {
            Ok(Self::lineage_ids(catalog, id)?.into_iter()
                .filter_map(|member| catalog.sessions.iter().find(|record| record.id == member))
                .map(|record| self.summary(record))
                .collect())
        })
    }

    /// Set/clear ``hidden`` across the branch lineage (ancestors and descendants
    /// through ``parent_id``), answering every flipped session's summary,
    /// target first.
    pub fn set_hidden_lineage(&self, id: &str, hidden: bool) -> Result<Vec<SessionSummary>> {
        self.set_hidden_lineage_inner(id, hidden, None)
    }

    /// Apply a scoped change only while the authorized lineage still matches the catalog.
    pub fn set_hidden_lineage_checked(
        &self, id: &str, hidden: bool, expected: &[SessionSummary],
    ) -> Result<Vec<SessionSummary>> {
        self.set_hidden_lineage_inner(id, hidden, Some(expected))
    }

    fn set_hidden_lineage_inner(
        &self, id: &str, hidden: bool, expected: Option<&[SessionSummary]>,
    ) -> Result<Vec<SessionSummary>> {
        self.with_catalog(true, |catalog| {
            let lineage = Self::lineage_ids(catalog, id)?;
            if let Some(expected) = expected {
                let summaries = lineage.iter()
                    .filter_map(|member| catalog.sessions.iter().find(|record| &record.id == member))
                    .map(|record| self.summary(record));
                ensure!(summaries.eq(expected.iter().cloned()), "The session lineage changed; retry the operation");
            }
            for member in &lineage {
                find_session_mut(catalog, member)?.hidden = hidden;
            }
            Ok(lineage.iter()
                .filter_map(|member| catalog.sessions.iter().find(|record| &record.id == member))
                .map(|record| self.summary(record))
                .collect())
        })
    }

    /// Set/clear ``hidden`` across the branch lineage, answering the target's summary.
    pub fn set_hidden(&self, id: &str, hidden: bool) -> Result<SessionSummary> {
        Ok(self.set_hidden_lineage(id, hidden)?.into_iter().next().expect("the target is in its own lineage"))
    }

    /// Search only catalog-visible sessions while the catalog lock prevents scope changes.
    pub fn search_history(&self, filter: &SessionQuery, query: &mercury_engine::history_search::Query) -> Result<HistorySearchPage> {
        self.with_catalog(false, |catalog| {
            if filter.project_id.as_ref().is_some_and(|id| ensure_project(catalog, id).is_err()) {
                return Err(UnknownSearchProject.into());
            }
            let mut sessions: Vec<_> = self.matching_sessions(catalog, filter)?.collect();
            fn recency(session: &SessionRecord) -> &str {
                session.last_active.as_deref().unwrap_or(&session.created_at).max(&session.created_at)
            }
            sessions.sort_by(|a, b| recency(b).cmp(recency(a)).then_with(|| a.id.cmp(&b.id)));
            let ids = sessions.iter().map(|session| session.id.clone()).collect::<Vec<_>>();
            let metadata: HashMap<_, _> = sessions.into_iter().map(|session| (session.id.as_str(), session)).collect();
            let page = mercury_engine::history_search::search(self.root(), &ids, query)?;
            let hits = page.hits.into_iter().filter_map(|matched| {
                let session = metadata.get(matched.session_id.as_str())?;
                Some(HistorySearchHit { title: session.title.clone(), project_id: session.project_id.clone(), archived: session.archived, matched })
            }).collect();
            Ok(HistorySearchPage { hits, next_offset: page.next_offset })
        })
    }

    /// Resolve a stored id, or an exact title, to a session id. An exact id
    /// wins; among title matches a non-archived chat wins.
    pub fn resolve_session_id(&self, target: &str) -> Result<Option<String>> {
        self.with_catalog(false, |catalog| {
            if catalog.sessions.iter().any(|record| record.id == target) {
                return Ok(Some(target.to_owned()));
            }
            let mut titled = catalog.sessions.iter().filter(|record| record.title == target);
            let pick = titled.clone().find(|record| !record.archived).or_else(|| titled.next());
            Ok(pick.map(|record| record.id.clone()))
        })
    }

    /// Re-home a stored session at `cwd`: the chat joins the project for that
    /// folder, creating the project when the catalog has none for it yet.
    pub fn move_session_workspace(&self, id: &str, cwd: &Path) -> Result<SessionSummary> {
        self.move_session_workspace_inner(id, cwd, None)
    }

    /// Like [`Self::move_session_workspace`], but the destination folder must
    /// still belong to the project authorized before the move.
    pub fn move_session_workspace_checked(
        &self,
        id: &str,
        cwd: &Path,
        expected_project_id: &str,
    ) -> Result<SessionSummary> {
        self.move_session_workspace_inner(id, cwd, Some(expected_project_id))
    }

    fn move_session_workspace_inner(
        &self,
        id: &str,
        cwd: &Path,
        expected_project_id: Option<&str>,
    ) -> Result<SessionSummary> {
        let cwd = fs::canonicalize(cwd).context("The workspace must be an existing folder")?;
        self.with_catalog(true, |catalog| self.assign_workspace(catalog, id, cwd, expected_project_id))
    }

    /// Commit an already resolved workspace and the caller's settings under one
    /// catalog lock. The caller holds the conversation writer. `save` must only
    /// touch that chat's settings and return an undo operation for a database
    /// failure. Neither callback may re-enter the catalog.
    pub fn move_session_workspace_at<Undo: FnOnce() -> Result<()>>(
        &self,
        id: &str,
        cwd: &Path,
        expected_project_id: Option<&str>,
        revision: Option<i64>,
        save: impl FnOnce() -> Result<Undo>,
    ) -> Result<SessionSummary> {
        self.holding_catalog(|| {
            ensure!(db::document_revision(&self.root, CATALOG)? == revision,
                "The project catalog changed. Refresh before moving this chat.");
            let current = fs::canonicalize(cwd).context("The workspace must be an existing folder")?;
            ensure!(current == cwd, "The workspace changed while moving this chat");
            let mut undo = None;
            let result = self.locked_catalog(true, |catalog| {
                let moved = self.assign_workspace(catalog, id, cwd.to_owned(), expected_project_id)?;
                undo = Some(save()?);
                Ok(moved)
            });
            if let (Err(error), Some(restore)) = (&result, undo) {
                restore().with_context(|| format!("Could not restore settings after a catalog failure: {error:#}"))?;
            }
            result
        })
    }

    fn assign_workspace(
        &self,
        catalog: &mut Catalog,
        id: &str,
        cwd: PathBuf,
        expected_project_id: Option<&str>,
    ) -> Result<SessionSummary> {
        ensure!(cwd.is_dir(), "The workspace must be an existing folder");
        find_session(catalog, id)?;
        let existing = catalog
            .projects
            .iter()
            .filter(|project| expected_project_id.is_none_or(|id| project.id == id))
            .find(|project| project.folder_list().iter().any(|folder| folder.path == cwd))
            .map(|project| project.id.clone());
        if let Some(expected) = expected_project_id {
            ensure!(existing.as_deref() == Some(expected), "The destination project changed. Retry the move.");
        }
        let project_id = match existing {
            Some(project_id) => project_id,
            None => {
                let name = cwd.file_name().unwrap_or(cwd.as_os_str()).to_string_lossy().into_owned();
                let project = Project {
                    id: new_id("project"),
                    name,
                    path: cwd.clone(),
                    archived: false,
                    folders: vec![ProjectFolder {
                        path: cwd, label: None, is_primary: true, added_at: Some(now()),
                    }],
                };
                let id = project.id.clone();
                catalog.projects.push(project);
                id
            }
        };
        let record = find_session_mut(catalog, id)?;
        record.project_id = Some(project_id);
        Ok(self.summary(record))
    }

    /// Rebuild the derived index for every currently visible catalog session.
    pub fn rebuild_history_search(&self) -> Result<usize> {
        self.with_catalog(false, |catalog| {
            let filter = SessionQuery { archive: ArchiveFilter::All, include_hidden: true, ..Default::default() };
            let ids = self.matching_sessions(catalog, &filter)?.map(|session| session.id.clone()).collect::<Vec<_>>();
            mercury_engine::history_search::rebuild(self.root(), &ids)
        })
    }

    /// Soft-hide/restore. No engine session is opened and no transcript is
    /// rewritten, including when another window currently owns the engine lock.
    pub fn set_archived(&self, id: &str, archived: bool) -> Result<SessionSummary> {
        self.set_session_flags(id, Some(archived), None)
    }

    /// Pin order is append order, as in the original desktop's pinSession().
    /// Unpinning/re-pinning moves a session to the end without changing its
    /// conversation activity timestamp or the transcript.
    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<SessionSummary> {
        self.set_session_flags(id, None, Some(pinned))
    }

    pub fn set_session_flags(&self, id: &str, archived: Option<bool>, pinned: Option<bool>) -> Result<SessionSummary> {
        self.with_catalog(true, |catalog| {
            let record = find_session_mut(catalog, id)?;
            if let Some(archived) = archived { record.archived = archived; }
            if let Some(pinned) = pinned { record.pinned = pinned; }
            let summary = self.summary(record);
            if archived == Some(true) && catalog.active_session.as_deref() == Some(id) {
                catalog.active_session = None;
            }
            match pinned {
                Some(true) if !catalog.pinned_order.iter().any(|p| p == id) => catalog.pinned_order.push(id.to_owned()),
                Some(false) => catalog.pinned_order.retain(|p| p != id),
                _ => {}
            }
            Ok(summary)
        })
    }

    /// Moves pinned `id` to just before pinned `before` (to the end when `before` is None), as a
    /// drag in the sidebar's pinned list drops it (reorderable-list.tsx). Moving onto itself is a
    /// no-op; a session that is not pinned, or a target that is not, is refused.
    pub fn move_pinned(&self, id: &str, before: Option<&str>) -> Result<()> {
        self.with_catalog(true, |catalog| {
            anyhow::ensure!(catalog.pinned_order.iter().any(|p| p == id), "Only a pinned chat can be reordered");
            if before == Some(id) { return Ok(()); }
            if let Some(target) = before {
                anyhow::ensure!(catalog.pinned_order.iter().any(|p| p == target), "Drop it onto another pinned chat");
            }
            catalog.pinned_order.retain(|p| p != id);
            let at = before.and_then(|target| catalog.pinned_order.iter().position(|p| p == target)).unwrap_or(catalog.pinned_order.len());
            catalog.pinned_order.insert(at, id.to_owned());
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mercury_engine::{Session, Status, Turn};

    #[test]
    fn archive_and_restore_survive_restart_without_rewriting_locked_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let summary = library
            .create_session(None, Some("A durable conversation"))
            .unwrap();
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![], context: String::new(),
            attachments: vec![],
            prompt: "Synthetic original prompt".into(),
            model: "fixture".into(),
            entries: vec![],
            status: Status::Complete,
        });
        crate::tests::save_history(&summary.directory, &history);
        let owned = Session::open(&summary.directory).unwrap();
        let before = mercury_engine::conversation_json(&summary.directory).unwrap();
        library.set_pinned(&summary.id, true).unwrap();
        library.set_archived(&summary.id, true).unwrap();
        assert!(library.active_session().unwrap().is_none());
        assert!(library.sessions(None).unwrap().is_empty());
        let reopened = Library::open(temp.path()).unwrap();
        let archived = reopened
            .list_sessions(&SessionQuery {
                archive: ArchiveFilter::Archived,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(archived.len(), 1);
        assert!(archived[0].archived && archived[0].pinned);
        assert_eq!(
            mercury_engine::conversation_json(&summary.directory).unwrap(),
            before
        );
        assert_eq!(owned.history(), &history);
        // Looking up/opening an intentionally archived chat does not silently
        // undo the user's archive (matches v0.23.3 manual archive provenance).
        reopened.select_session(&summary.id).unwrap();
        assert!(reopened.session(&summary.id).unwrap().archived);
        reopened.set_archived(&summary.id, false).unwrap();
        assert_eq!(reopened.sessions(None).unwrap().len(), 1);
        assert!(
            reopened
                .list_sessions(&SessionQuery {
                    archive: ArchiveFilter::Archived,
                    ..Default::default()
                })
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reopened.session(&summary.id).unwrap().updated_at,
            summary.updated_at
        );
        assert_eq!(
            mercury_engine::conversation_json(&summary.directory).unwrap(),
            before
        );
    }

    #[test]
    fn a_dragged_pin_lands_before_its_target_and_survives_reopening() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let ids: Vec<String> = ["One", "Two", "Three"].iter().map(|title| {
            let session = library.create_session(None, Some(title)).unwrap();
            library.set_pinned(&session.id, true).unwrap();
            session.id
        }).collect();
        let order = |library: &Library| library.list_sessions(&SessionQuery { pinned: Some(true), ..Default::default() }).unwrap()
            .into_iter().map(|s| s.id).collect::<Vec<_>>();
        library.move_pinned(&ids[2], Some(&ids[0])).unwrap();
        assert_eq!(order(&library), [ids[2].clone(), ids[0].clone(), ids[1].clone()]);
        library.move_pinned(&ids[2], None).unwrap();
        library.move_pinned(&ids[1], Some(&ids[1])).unwrap();
        assert_eq!(order(&Library::open(temp.path()).unwrap()), ids);
        let loose = library.create_session(None, Some("Loose")).unwrap();
        assert!(library.move_pinned(&loose.id, None).is_err());
        assert!(library.move_pinned(&ids[0], Some(&loose.id)).is_err());
    }

    #[test]
    fn pin_order_is_durable_and_unpin_does_not_fabricate_recent_activity() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let a = library.create_session(None, Some("First")).unwrap();
        let b = library.create_session(None, Some("Second")).unwrap();
        let c = library.create_session(None, Some("Third")).unwrap();
        library.set_pinned(&a.id, true).unwrap();
        library.set_pinned(&b.id, true).unwrap();
        library.set_pinned(&a.id, true).unwrap();
        let reopened = Library::open(temp.path()).unwrap();
        let pinned = SessionQuery {
            pinned: Some(true),
            ..Default::default()
        };
        assert_eq!(
            reopened
                .list_sessions(&pinned)
                .unwrap()
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            [a.id.as_str(), b.id.as_str()]
        );
        reopened.set_pinned(&a.id, false).unwrap();
        reopened.set_pinned(&a.id, true).unwrap();
        assert_eq!(
            reopened
                .list_sessions(&pinned)
                .unwrap()
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            [b.id.as_str(), a.id.as_str()]
        );
        assert_eq!(reopened.session(&a.id).unwrap().updated_at, a.updated_at);
        assert!(!reopened.session(&c.id).unwrap().pinned);
    }

    #[test]
    fn title_id_origin_and_archive_filters_compose_with_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path().join("library")).unwrap();
        let folder = temp.path().join("project");
        fs::create_dir(&folder).unwrap();
        let project = library.add_project(&folder).unwrap();
        let archived = library
            .create_session(Some(&project.id), Some("Release PLAN"))
            .unwrap();
        let active = library.create_session(None, Some("Release notes")).unwrap();
        library
            .with_catalog(true, |catalog| {
                find_session_mut(catalog, &archived.id)?.source = SessionSource::Upstream {
                    database: temp.path().join("synthetic.db"),
                    session_id: "Mercury-ORIGIN-42".into(),
                    imported_at: now(),
                };
                Ok(())
            })
            .unwrap();
        library.set_archived(&archived.id, true).unwrap();
        assert_eq!(
            library
                .list_sessions(&SessionQuery {
                    search: "release".into(),
                    ..Default::default()
                })
                .unwrap()[0]
                .id,
            active.id
        );
        for search in [&archived.id, "origin-42", "PLAN"] {
            let result = library
                .list_sessions(&SessionQuery {
                    project_id: Some(project.id.clone()),
                    archive: ArchiveFilter::Archived,
                    search: search.to_string(),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].id, archived.id);
        }
        assert_eq!(
            library
                .list_sessions(&SessionQuery {
                    archive: ArchiveFilter::All,
                    search: "release".into(),
                    ..Default::default()
                })
                .unwrap()
                .len(),
            2
        );
        assert!(library.set_archived("unknown", true).is_err());
        assert!(library.set_pinned("unknown", true).is_err());
    }

    #[test]
    fn a_chat_is_deleted_while_its_memory_copy_is_unfinished() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let bound = library.create_session(None, Some("Copied")).unwrap();
        let plain = library.create_session(None, Some("Not copied")).unwrap();
        let saved = serde_json::json!({"version":1,"turns":[],"authority":{"receipts":[{"capture":{"staging":true}}]}});
        mercury_engine::restore_conversation(&bound.directory, saved).unwrap();
        fs::write(bound.directory.join("gateway.json"), br#"{"memory_binding":{"rel_id":"r"}}"#).unwrap();
        library.create_session(None, Some("Open")).unwrap();
        for chat in [&bound, &plain] {
            library.set_archived(&chat.id, true).unwrap();
            library.delete_archived(&chat.id).unwrap();
            assert!(!chat.directory.exists());
        }
        // Only the copied chat leaves a removal request, and it survives reopening.
        assert_eq!(Library::open(temp.path()).unwrap().pending_memory_deletions().unwrap(), [bound.id.clone()]);
        library.acknowledge_memory_deletion(&bound.id).unwrap();
        assert!(library.pending_memory_deletions().unwrap().is_empty());
    }

    #[test]
    fn old_catalogs_upgrade_additively_and_project_selection_skips_archive() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let a = library
            .create_session(None, Some("Existing version one"))
            .unwrap();
        let b = library.create_session(None, Some("Archive me")).unwrap();
        let path = temp.path().join("library.json");
        let mut json = crate::tests::catalog_as_file(temp.path());
        json.as_object_mut().unwrap().remove("pinned_order");
        for row in json["sessions"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("archived");
            row.as_object_mut().unwrap().remove("pinned");
        }
        atomic_json(&path, &json).unwrap();
        let reopened = Library::open(temp.path()).unwrap();
        assert!(!reopened.session(&a.id).unwrap().archived);
        assert!(!reopened.session(&a.id).unwrap().pinned);
        reopened.set_archived(&b.id, true).unwrap();
        reopened.select_project(None).unwrap();
        assert_eq!(reopened.active_session().unwrap().unwrap().id, a.id);
    }

    #[test]
    fn hidden_chats_leave_the_default_list_but_resolve_and_persist() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let hidden = library.create_session(None, Some("Secret chat")).unwrap();
        let visible = library.create_session(None, Some("Open chat")).unwrap();
        // A branch child shares the lineage: hiding the parent hides it too.
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![], context: String::new(),
            attachments: vec![],
            prompt: "Synthetic parent prompt".into(),
            model: "fixture".into(),
            entries: vec![],
            status: Status::Complete,
        });
        crate::tests::save_history(&hidden.directory, &history);
        let child = library.branch_session(&hidden.id, 1, None).unwrap();
        let expected = library.lineage_sessions(&hidden.id).unwrap();
        let changed = library.set_hidden_lineage_checked(&hidden.id, true, &expected).unwrap();
        assert_eq!(changed.len(), 2);
        assert!(changed.iter().all(|session| session.hidden));
        assert_eq!(library.rebuild_history_search().unwrap(), 2);
        assert!(library.session(&child.id).unwrap().hidden, "the lineage follows the parent");
        let ids = |query: &SessionQuery| library.list_sessions(query).unwrap().into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(&SessionQuery::default()), [visible.id.clone()]);
        let all = SessionQuery { include_hidden: true, ..Default::default() };
        assert!(ids(&all).contains(&hidden.id) && ids(&all).contains(&child.id));
        // The hidden chat is still resumable by id and by exact title.
        assert_eq!(library.resolve_session_id(&hidden.id).unwrap(), Some(hidden.id.clone()));
        assert_eq!(library.resolve_session_id("Secret chat").unwrap(), Some(hidden.id.clone()));
        assert_eq!(library.resolve_session_id("no such chat").unwrap(), None);
        let reopened = Library::open(temp.path()).unwrap();
        assert!(reopened.session(&hidden.id).unwrap().hidden, "hidden survives reopening");
        assert_eq!(reopened.sessions(None).unwrap().len(), 1);
        reopened.set_hidden(&child.id, false).unwrap();
        assert!(!reopened.session(&hidden.id).unwrap().hidden, "unhiding one lineage member unhides its ancestors");
        assert_eq!(reopened.sessions(None).unwrap().len(), 3);
        assert!(library.set_hidden("unknown", true).is_err());
    }

    #[test]
    fn the_archived_view_recovers_a_hidden_chat_that_other_listings_leave_out() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let chat = library.create_session(None, Some("Recover me")).unwrap();
        library.set_archived(&chat.id, true).unwrap();
        library.set_hidden(&chat.id, true).unwrap();
        let ids = |query: &SessionQuery| library.list_sessions(query).unwrap().into_iter().map(|s| s.id).collect::<Vec<_>>();
        // Active and all-chat listings still keep hidden rows out.
        assert!(ids(&SessionQuery::default()).is_empty());
        assert!(ids(&SessionQuery { archive: ArchiveFilter::All, ..Default::default() }).is_empty());
        // The archived view is the recovery surface for a chat that is hidden and archived.
        assert_eq!(ids(&SessionQuery { archive: ArchiveFilter::Archived, ..Default::default() }), [chat.id.clone()]);
        assert_eq!(ids(&SessionQuery { archive: ArchiveFilter::Archived, include_hidden: true, ..Default::default() }), [chat.id.clone()]);
        let reopened = Library::open(temp.path()).unwrap();
        assert_eq!(reopened.list_sessions(&SessionQuery { archive: ArchiveFilter::Archived, ..Default::default() }).unwrap().len(), 1);
    }

    #[test]
    fn an_exact_id_wins_over_a_title_and_an_active_chat_wins_over_an_archive() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let old = library.create_session(None, Some("Same title")).unwrap();
        library.set_archived(&old.id, true).unwrap();
        let active = library.create_session(None, Some("Same title")).unwrap();
        library.create_session(None, Some(&old.id)).unwrap();
        assert_eq!(library.resolve_session_id(&old.id).unwrap().as_ref(), Some(&old.id));
        assert_eq!(library.resolve_session_id("Same title").unwrap(), Some(active.id));
    }

    #[test]
    fn moving_a_stored_chat_homes_it_at_the_new_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let folder = temp.path().join("elsewhere");
        fs::create_dir(&folder).unwrap();
        let chat = library.create_session(None, Some("Movable")).unwrap();
        let moved = library.move_session_workspace(&chat.id, &folder).unwrap();
        let project_id = moved.project_id.clone().expect("the move assigns a project");
        assert_eq!(library.workspace_for_session(&chat.id).unwrap(), Some(fs::canonicalize(&folder).unwrap()));
        assert_eq!(library.resolve_session_id(&chat.id).unwrap(), Some(chat.id.clone()));
        assert_eq!(library.resolve_session_id("Movable").unwrap(), Some(chat.id.clone()));
        assert_eq!(library.resolve_session_id("no such chat").unwrap(), None);
        // A second move to the same folder reuses the project instead of duplicating it.
        let other = library.create_session(None, Some("Also movable")).unwrap();
        assert_eq!(library.move_session_workspace(&other.id, &folder).unwrap().project_id.as_deref(), Some(project_id.as_str()));
        assert_eq!(library.projects().unwrap().len(), 1);
        // The checked move refuses when the destination project changed hands.
        assert!(library.move_session_workspace_checked(&chat.id, &folder, "project-stale").is_err());
        assert!(library.move_session_workspace_checked(&chat.id, &folder, &project_id).is_ok());
        let reopened = Library::open(temp.path()).unwrap();
        assert_eq!(reopened.workspace_for_session(&chat.id).unwrap(), Some(fs::canonicalize(&folder).unwrap()));
        assert!(library.move_session_workspace("unknown", &folder).is_err());
        assert!(library.move_session_workspace(&chat.id, &temp.path().join("missing")).is_err());
    }

    #[test]
    fn checked_workspace_writes_fence_stale_changes_and_undo_a_failed_database_commit() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let chat = library.create_session(None, None).unwrap();
        let dir = root.path().canonicalize().unwrap().join("dest");
        fs::create_dir(&dir).unwrap();
        let revision = library.catalog_revision();
        let project = library.create_project(&dir, Some("Active"), false).unwrap();
        let never = || -> Result<fn() -> Result<()>> { panic!("settings must not be touched") };
        assert!(library.move_session_workspace_at(&chat.id, &dir, None, revision, never).is_err());
        let revision = library.catalog_revision();
        assert!(library.move_session_workspace_at(&chat.id, &dir, Some("other"), revision, never).is_err());
        // A canonical Windows path has a verbatim prefix that normalizes ".." during join.
        let noncanonical = root.path().join("dest").join("..").join("dest");
        assert_ne!(noncanonical, dir);
        assert_eq!(noncanonical.canonicalize().unwrap(), dir);
        let error = library.move_session_workspace_at(&chat.id, &noncanonical, None, revision, never).unwrap_err();
        assert!(error.to_string().contains("changed while moving"));
        let missing = dir.join("missing");
        let error = library.move_session_workspace_at(&chat.id, &missing, None, revision, never).unwrap_err();
        assert!(error.to_string().contains("existing folder"));
        let fail = || -> Result<fn() -> Result<()>> { bail!("settings failure") };
        let error = library.move_session_workspace_at(&chat.id, &dir, None, revision, fail).unwrap_err();
        assert!(error.to_string().contains("settings failure"));
        assert_eq!(library.catalog_revision(), revision);
        let state = std::cell::Cell::new("old");
        db::open(library.root()).unwrap().execute_batch(
            "CREATE TRIGGER refuse_move BEFORE UPDATE ON documents WHEN new.name='catalog'
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;"
        ).unwrap();
        let error = library.move_session_workspace_at(&chat.id, &dir, Some(&project.id), revision, || {
            state.set("new");
            Ok(|| {
                assert_eq!(state.replace("restored"), "new");
                Ok(())
            })
        }).unwrap_err();
        assert!(format!("{error:#}").contains("test failure"));
        assert_eq!(state.get(), "restored");
        assert_eq!(library.session(&chat.id).unwrap().project_id, None);
    }

    #[test]
    fn guarded_workspace_write_returns_the_committed_project() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let chat = library.create_session(None, None).unwrap();
        let path = root.path().canonicalize().unwrap().join("new");
        fs::create_dir(&path).unwrap();
        let saved = std::cell::Cell::new(false);
        let moved = library.move_session_workspace_at(&chat.id, &path, None, library.catalog_revision(), || {
            saved.set(true);
            Ok(|| panic!("a committed move must keep its settings"))
        }).unwrap();
        assert!(saved.get());
        assert_eq!(moved.project_id, library.session(&chat.id).unwrap().project_id);
        assert_eq!(library.workspace_for_session(&chat.id).unwrap().unwrap(), path);
    }

    #[test]
    fn hidden_flip_tolerates_a_deleted_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![], context: String::new(),
            attachments: vec![],
            prompt: "Synthetic prompt".into(),
            model: "fixture".into(),
            entries: vec![],
            status: Status::Complete,
        });
        let grandparent = library.create_session(None, Some("Grandparent")).unwrap();
        crate::tests::save_history(&grandparent.directory, &history);
        let parent = library.branch_session(&grandparent.id, 1, None).unwrap();
        let child = library.branch_session(&parent.id, 1, None).unwrap();
        let expected = library.lineage_sessions(&child.id).unwrap();
        // Deleting the middle record must not break hiding the child: the
        // upward walk stops at the gap instead of failing the whole flip.
        library.with_catalog(true, |catalog| {
            catalog.sessions.retain(|record| record.id != parent.id);
            Ok(())
        }).unwrap();
        assert!(library.set_hidden_lineage_checked(&child.id, true, &expected).is_err());
        assert!(!library.session(&child.id).unwrap().hidden);
        let flipped = library.set_hidden_lineage(&child.id, true).unwrap();
        assert_eq!(flipped[0].id, child.id);
        assert!(flipped.iter().all(|summary| summary.hidden), "{flipped:?}");
        assert!(library.session(&child.id).unwrap().hidden);
        assert!(!library.session(&grandparent.id).unwrap().hidden, "the walk stops at the missing record");
        assert_eq!(library.lineage_sessions(&child.id).unwrap().len(), 1);
    }

    #[test]
    fn a_branch_inherits_hidden_and_archived_from_its_parent() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![], context: String::new(),
            attachments: vec![],
            prompt: "Synthetic prompt".into(),
            model: "fixture".into(),
            entries: vec![],
            status: Status::Complete,
        });
        let parent = library.create_session(None, Some("Put away")).unwrap();
        crate::tests::save_history(&parent.directory, &history);
        library.set_hidden(&parent.id, true).unwrap();
        library.set_archived(&parent.id, true).unwrap();
        let project = library.add_project(temp.path()).unwrap();
        let active = library.create_session(Some(&project.id), Some("Still here")).unwrap();
        let child = library.branch_session_keyed(&parent.id, None, None, None).unwrap();
        assert_eq!(library.active_session().unwrap().unwrap().id, active.id);
        assert_eq!(library.selected_project().unwrap().map(|p| p.id), Some(project.id));
        assert!(child.hidden, "branching must not resurface a hidden chat");
        assert!(child.archived, "branching must not resurface an archived chat");
        assert!(library.session(&child.id).unwrap().hidden);
        let desktop_child = library.branch_session(&parent.id, 1, None).unwrap();
        assert!(desktop_child.hidden && desktop_child.archived);
    }

    #[test]
    fn branching_is_bounded_per_parent() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![], context: String::new(),
            attachments: vec![],
            prompt: "Synthetic prompt".into(),
            model: "fixture".into(),
            entries: vec![],
            status: Status::Complete,
        });
        let parent = library.create_session(None, Some("Popular parent")).unwrap();
        crate::tests::save_history(&parent.directory, &history);
        let keyed = library.branch_session_keyed(&parent.id, None, None, Some("retry-me")).unwrap();
        assert_eq!(library.active_session().unwrap().unwrap().id, keyed.id);
        // Older branches may keep their origin without a parent_id.
        library.with_catalog(true, |catalog| {
            find_session_mut(catalog, &keyed.id)?.parent_id = None;
            Ok(())
        }).unwrap();
        for _ in 0..31 {
            library.branch_session_keyed(&parent.id, None, None, None).unwrap();
        }
        assert_eq!(library.branches(&parent.id).unwrap().len(), 32);
        let refused = library.branch_session_keyed(&parent.id, None, None, None).unwrap_err();
        assert!(format!("{refused:#}").contains("maximum number of branches"), "{refused:#}");
        assert_eq!(library.branches(&parent.id).unwrap().len(), 32, "a refused branch copies nothing");
        // An idempotent retry of an existing branch still answers its child.
        let retry = library.branch_session_keyed(&parent.id, None, None, Some("retry-me")).unwrap();
        assert_eq!(retry.id, keyed.id);
    }
}
