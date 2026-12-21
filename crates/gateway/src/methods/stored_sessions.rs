//! Stored-session verbs: `session.set_hidden`, `session.save`, and
//! `session.branch_stored`. They answer from the durable catalog first (a
//! stored id needs no live agent); a live session, when one is open,
//! follows the change. `move_session_to_workspace` is the internal re-home
//! `session.branch_stored` runs for an explicit `cwd`.
use super::{workspace_move::{session_address, workspace_target}, *};

fn not_found(message: &str) -> RpcError {
    RpcError::new(4004, "not_found", message.to_owned())
}

/// Publish a complete export under a fresh name even when several saves use the same stamp.
pub(super) fn publish_export(dir: &std::path::Path, stamp: &str, document: &Value) -> Result<std::path::PathBuf> {
    use std::io::Write as _;

    std::fs::create_dir_all(dir)?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut staged, document)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    for suffix in 0u64.. {
        let name = if suffix == 0 {
            format!("hermes_conversation_{stamp}.json")
        } else {
            format!("hermes_conversation_{stamp}_{suffix}.json")
        };
        let path = dir.join(name);
        match staged.persist_noclobber(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => staged = error.file,
            Err(error) => return Err(error.error.into()),
        }
    }
    unreachable!("the export filename suffix space is exhausted")
}

impl Shared {
    /// `session.set_hidden`: set/clear `hidden` on a session and its lineage.
    /// A live runtime id resolves first, then a stored id, key, or exact title.
    pub(super) async fn session_set_hidden(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let Some(hidden) = params.get("hidden") else {
            return Err(RpcError::invalid("hidden required"));
        };
        let hidden = hidden
            .as_bool()
            .ok_or_else(|| RpcError::invalid("hidden must be a boolean"))?;
        let target = session_address(params, "session_id is required")?;
        // Quiet live lookup: a stored id that is not in memory is this method's
        // expected second tier, not a rejection.
        let live = self.sessions.lock().await.get(&target).cloned();
        let stored = match &live {
            Some(session) => lock(&session.summary).id.clone(),
            None => {
                let library = self.library.clone();
                let target = target.clone();
                blocking(move || Ok(library.resolve_session_id(&target)?))
                    .await?
                    .ok_or_else(|| not_found("session not found"))?
            }
        };
        let library = self.library.clone();
        let stored_for_flip = stored.clone();
        // The flip covers the whole lineage, so every flipped chat's live
        // summary is refreshed, not only the target's.
        let flipped = if let Some(actor) = &peer.member {
            let expected = blocking({
                let library = library.clone();
                let id = stored_for_flip.clone();
                move || library.lineage_sessions(&id)
            }).await?;
            for session in &expected {
                self.authorize_member_session(actor, session, &["archive_session"])?;
            }
            blocking(move || library.set_hidden_lineage_checked(&stored_for_flip, hidden, &expected)).await?
        } else {
            blocking(move || library.set_hidden_lineage(&stored_for_flip, hidden)).await?
        };
        let summary = flipped.first().expect("the target is in its own lineage").clone();
        for flipped_summary in &flipped {
            // Refetch every live session after the flip, the target
            // included: the pre-flip Arc may have been closed and reopened
            // as a different object while the flip awaited.
            let live_session = self.sessions.lock().await.get(&flipped_summary.id).cloned();
            if let Some(session) = live_session {
                *lock(&session.summary) = flipped_summary.clone();
                self.emit(&session, "session.info", self.info(&session));
            }
        }
        Ok(json!({"hidden": hidden, "session_key": summary.id}))
    }

    /// `session.save`: render the export document (the `session.export` JSON
    /// shape) into `<profile>/sessions/saved/`, as classic `/save` does.
    pub(super) async fn session_save(self: &Arc<Self>, params: &Value) -> RpcResult {
        let session = self.resolve(params).await?;
        let info = self.info(&session);
        let sid = lock(&session.summary).id.clone();
        let messages = {
            let view = lock(&session.view);
            transcript(&sid, &view.history, Some(&view.authority))
        };
        let document = session_export::document(&sid, &info, messages);
        let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string();
        let dir = self.library.root().join("sessions").join("saved");
        let write = blocking(move || publish_export(&dir, &stamp, &document)).await?;
        Ok(json!({"file": write.to_string_lossy()}))
    }

    /// `session.branch_stored`: whole-session branch of a stored parent
    /// without the transcript crossing the wire. Mercury's `session.branch`
    /// with omitted messages already answers this shape; the parent may be
    /// stored-only because opening it needs no live agent here. An explicit
    /// `cwd` re-homes the child after the copy.
    pub(super) async fn session_branch_stored(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let parent = required_string(params, "parent_session_id")?.to_owned();
        let destination = if params.get("cwd").is_some_and(|cwd| !cwd.is_null()) {
            if !peer.local_native && peer.member.is_none() {
                return Err(RpcError::new(
                    4403,
                    "permission_denied",
                    "This needs the private profile client",
                ));
            }
            let cwd = workspace_target(params)?;
            let project = self.authorize_workspace_destination(peer, &cwd, &["create_session", "set_session_cwd"])?;
            let requested = optional_string(params, "expected_project_id")?;
            if let (Some(expected), Some(allowed)) = (requested, project.as_deref())
                && expected != allowed {
                return Err(RpcError::invalid("The destination project changed"));
            }
            Some((cwd, project.or_else(|| requested.map(str::to_owned))))
        } else {
            None
        };
        // A concurrent keyed retry must not adopt a child while its
        // creating request can still remove that child after a failed move.
        let _keyed = if params["idempotency_key"].is_string() {
            Some(self.creates.lock().await)
        } else {
            None
        };
        let mut inner = params.clone();
        inner["session_id"] = json!(parent);
        let (mut result, created) = self.branch_with_status(&inner, peer, true).await?;
        if let Some((cwd, project)) = destination {
            let child = required_string(&result, "stored_session_id")?.to_owned();
            let revision = self.library.catalog_revision();
            if let Err(error) = self.move_session_to_workspace(child.clone(), cwd, peer, project, revision).await {
                if created {
                    self.cleanup_failed_branch_child(&child, peer).await;
                }
                return Err(error);
            }
            if let Some(session) = self.sessions.lock().await.get(&child).cloned() {
                result["info"] = self.info(&session);
            }
        }
        Ok(result)
    }

    /// Remove a just-branched child whose workspace move failed. The live
    /// child is closed first (catalog deletion refuses a session that
    /// still has viewers or a live Arc outside the table), then the child
    /// is archived and deleted as the internal owner, so cleanup never
    /// depends on the caller's own publication permissions. Failures are
    /// logged: an orphan that survives cleanup must not fail silently.
    async fn cleanup_failed_branch_child(self: &Arc<Self>, child: &str, peer: &Peer) {
        let live = self.sessions.lock().await.remove(child);
        if let Some(session) = &live {
            peer.unsubscribe(session, child);
        }
        drop(live);
        let owner = Peer {
            id: "branch-cleanup".to_owned(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: true,
            provider_admin: true,
            verified_identity: None,
            member: None,
            principal: None,
            allow_unattached: false,
        };
        let archived = json!({"session_id": child, "archived": true});
        if let Err(failure) = self.catalog_edit("catalog.session.set", &archived, &owner).await {
            eprintln!("Branch cleanup: could not archive orphaned branch {child}: {failure:?}");
        }
        let delete = json!({"session_id": child});
        if let Err(failure) = self.catalog_edit("catalog.session.delete", &delete, &owner).await {
            eprintln!("Branch cleanup: could not delete orphaned branch {child}: {failure:?}");
            let library = self.library.clone();
            let child_id = child.to_owned();
            if let Err(failure) = blocking(move || {
                let _ = library.set_session_flags(&child_id, Some(true), None);
                library.delete_archived(&child_id)
            })
            .await
            {
                eprintln!("Branch cleanup: library fallback could not delete orphaned branch {child}: {failure:?}");
            }
        }
    }

}
