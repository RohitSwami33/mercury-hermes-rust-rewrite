//! Stored-session verbs: `session.set_hidden`, `session.workspace.move`,
//! `session.save`, `session.branch_stored`, and `session.undo`. The first
//! three answer from the durable catalog first (a stored id needs no live
//! agent); a live session, when one is open, follows the change.
use super::*;

fn not_found(message: &str) -> RpcError {
    RpcError::new(4004, "not_found", message.to_owned())
}

/// `git -C <cwd> <args>` trimmed, `None` when git or the probe fails.
fn git_probe(cwd: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Upstream's branch probe: the current branch, or the short HEAD when detached.
fn git_branch(cwd: &std::path::Path) -> Option<String> {
    git_probe(cwd, &["branch", "--show-current"])
        .or_else(|| git_probe(cwd, &["rev-parse", "--short", "HEAD"]))
}

/// Branch and repo root for `cwd`, probed off the async worker: git can
/// stall on a slow filesystem, so the probe runs blocking with a timeout
/// and answers `None` past it instead of wedging dispatch.
async fn git_info(cwd: &std::path::Path) -> (Option<String>, Option<String>) {
    let cwd = cwd.to_owned();
    let probed = tokio::task::spawn_blocking(move || {
        (git_branch(&cwd), git_probe(&cwd, &["rev-parse", "--show-toplevel"]))
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), probed)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or((None, None))
}

/// The addressed session: `session_id` wins over `session_key`, matching
/// member authorization, and a request carrying both names for different
/// chats is refused rather than resolved by precedence.
fn session_address(params: &Value, missing: &str) -> std::result::Result<String, RpcError> {
    let by_id = optional_string(params, "session_id")?.filter(|value| !value.is_empty());
    let by_key = optional_string(params, "session_key")?.filter(|value| !value.is_empty());
    match (by_id, by_key) {
        (Some(id), Some(key)) if id != key => Err(RpcError::invalid(
            "session_id and session_key disagree; name one session",
        )),
        (Some(id), _) => Ok(id.to_owned()),
        (_, Some(key)) => Ok(key.to_owned()),
        _ => Err(RpcError::invalid(missing)),
    }
}

/// Absolute-path validation shared with `session.cwd.set`.
fn workspace_target(params: &Value) -> std::result::Result<std::path::PathBuf, RpcError> {
    let raw = required_string(params, "cwd")?.trim().to_owned();
    if raw.is_empty() {
        return Err(RpcError::invalid("cwd required"));
    }
    let expanded = if raw == "~" {
        std::env::var_os("HOME").map(std::path::PathBuf::from)
    } else if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(rest))
    } else {
        Some(std::path::PathBuf::from(&raw))
    };
    let candidate = expanded.ok_or_else(|| RpcError::invalid("cwd home directory is not available"))?;
    if !candidate.is_absolute() {
        return Err(RpcError::invalid("cwd must be an absolute path"));
    }
    let target = std::fs::canonicalize(&candidate)
        .map_err(|_| RpcError::invalid(format!("working directory does not exist: {raw}")))?;
    if !target.is_dir() {
        return Err(RpcError::invalid("cwd must be an existing directory"));
    }
    Ok(target)
}

impl Shared {
    /// `session.set_hidden`: set/clear `hidden` on a session and its lineage.
    /// A live runtime id resolves first, then a stored id, key, or exact title.
    pub(super) async fn session_set_hidden(self: &Arc<Self>, params: &Value) -> RpcResult {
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
        let flipped = blocking(move || Ok(library.set_hidden_lineage(&stored_for_flip, hidden)?)).await?;
        let summary = flipped.first().expect("the target is in its own lineage").clone();
        for flipped_summary in &flipped {
            let live_session = if flipped_summary.id == stored {
                live.clone()
            } else {
                self.sessions.lock().await.get(&flipped_summary.id).cloned()
            };
            if let Some(session) = live_session {
                *lock(&session.summary) = flipped_summary.clone();
                self.emit(&session, "session.info", self.info(&session));
            }
        }
        Ok(json!({"hidden": hidden, "session_key": summary.id}))
    }

    /// `session.workspace.move`: re-home a stored session at a new cwd. The
    /// catalog records the move first; a live agent then follows, even while
    /// its turn runs, so tools never keep the workspace the session left.
    pub(super) async fn session_workspace_move(self: &Arc<Self>, params: &Value) -> RpcResult {
        let target = session_address(params, "session_key required")?;
        let cwd = workspace_target(params)?;
        let (branch, root) = git_info(&cwd).await;
        // A draft has no row yet in upstream; Mercury drafts do, but a live
        // session without a catalog row still takes the live re-home below.
        let live_first = self.sessions.lock().await.get(&target).cloned();
        let live_id = live_first.as_ref().map(|session| lock(&session.summary).id.clone());
        let library = self.library.clone();
        let target_for_store = target.clone();
        let cwd_for_store = cwd.clone();
        let stored = blocking(move || Ok(library.resolve_session_id(&target_for_store)?)).await?;
        let moved = match &stored {
            Some(id) => {
                let library = self.library.clone();
                let id = id.clone();
                let cwd = cwd_for_store.clone();
                Some(blocking(move || library.move_session_workspace(&id, &cwd)).await?)
            }
            None if live_id.is_none() => return Err(not_found("session not found")),
            None => None,
        };
        let stored_id = moved
            .as_ref()
            .map(|summary| summary.id.clone())
            .or_else(|| live_id.clone());
        let live = match &stored_id {
            Some(id) => self.sessions.lock().await.get(id).cloned(),
            None => live_first,
        };
        if let Some(session) = live {
            {
                let mut engine = session.engine.lock().await;
                engine.set_workspace_root(&cwd).map_err(RpcError::internal)?;
                let mut members = session.member_engines.lock().await;
                for variant in members.values_mut() {
                    variant.set_workspace_root(&cwd).map_err(RpcError::internal)?;
                }
            }
            // Lock order matches `session.cwd.set`: summary, settings, config, view.
            let save_result = {
                let mut summary = lock(&session.summary);
                if let Some(moved) = &moved {
                    summary.project_id = moved.project_id.clone();
                }
                let mut settings = lock(&session.settings);
                let _config = lock(&session.config);
                let mut view = lock(&session.view);
                let mut saved = settings.clone();
                saved.cwd = Some(cwd.clone());
                saved.cwd_explicit = true;
                saved.metadata_revision += 1;
                if let Some(policy) = &mut saved.shell_policy {
                    policy.cwd = cwd.clone();
                }
                let result = saved.save(&session.dir);
                if result.is_ok() {
                    *settings = saved;
                    view.revision += 1;
                }
                result
            };
            save_result.map_err(RpcError::internal)?;
            let info = self.info(&session);
            self.emit(&session, "session.info", info);
        }
        Ok(json!({"cwd": cwd, "branch": branch, "git_repo_root": root}))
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
        let document = session_export_document(&sid, &info, messages);
        let content = serde_json::to_string_pretty(&document).unwrap_or_default();
        let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
        let dir = self.library.root().join("sessions").join("saved");
        let write = tokio::task::spawn_blocking(move || -> std::result::Result<std::path::PathBuf, RpcError> {
            std::fs::create_dir_all(&dir).map_err(RpcError::internal)?;
            let mut path = dir.join(format!("hermes_conversation_{stamp}.json"));
            let mut suffix = 1u32;
            while path.exists() {
                path = dir.join(format!("hermes_conversation_{stamp}_{suffix}.json"));
                suffix += 1;
            }
            std::fs::write(&path, format!("{content}\n")).map_err(RpcError::internal)?;
            Ok(path)
        })
        .await
        .map_err(|_| RpcError::internal("spawn_blocking failed"))??;
        Ok(json!({"file": write.to_string_lossy()}))
    }

    /// `session.branch_stored`: whole-session branch of a stored parent
    /// without the transcript crossing the wire. Mercury's `session.branch`
    /// with omitted messages already answers this shape; the parent may be
    /// stored-only because opening it needs no live agent here. An explicit
    /// `cwd` re-homes the child after the copy.
    pub(super) async fn session_branch_stored(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let parent = required_string(params, "parent_session_id")?.to_owned();
        let wants_cwd = params.get("cwd").is_some_and(|cwd| !cwd.is_null());
        if wants_cwd {
            // The cwd move is a workspace move: only peers who may call
            // `session.workspace.move` directly (the private local client,
            // or a scoped member) may reach it through a branch. Validate
            // the folder before copying so a bad cwd leaves no orphan child.
            if !peer.local_native && peer.member.is_none() {
                return Err(RpcError::new(
                    4403,
                    "permission_denied",
                    "This needs the private profile client",
                ));
            }
            workspace_target(params)?;
        }
        let mut inner = params.clone();
        inner["session_id"] = json!(parent);
        let mut result = self.branch(&inner, peer, true).await?;
        if wants_cwd {
            let child = result["stored_session_id"].as_str().unwrap_or_default().to_owned();
            if let Err(error) = self
                .session_workspace_move(&json!({"session_key": child, "cwd": params["cwd"]}))
                .await
            {
                // Best effort: remove the just-copied child rather than
                // leaving an orphan the caller never asked to keep.
                let id = json!({"session_id": child});
                let _ = self.catalog_edit("catalog.session.set", &json!({"session_id": child, "archived": true}), peer).await;
                let _ = self.catalog_edit("catalog.session.delete", &id, peer).await;
                return Err(error);
            }
            if let Some(session) = self.sessions.lock().await.get(&child).cloned() {
                result["info"] = self.info(&session);
            }
        }
        Ok(result)
    }

    /// `session.undo`: drop the last user turn (and everything after it) from
    /// an idle session. The committed-rewind machinery owns the truncation,
    /// its memory-source rollback, and the revision fencing; `removed` counts
    /// transcript messages, as upstream counts history rows.
    pub(super) async fn session_undo(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if let Some(intent) = params.get("intent").filter(|value| !value.is_null()) {
            if !matches!(intent.as_str(), Some("retry" | "undo")) {
                return Err(RpcError::invalid("intent must be retry or undo"));
            }
        }
        let session = self.attached(params, peer).await?;
        let sid = lock(&session.summary).id.clone();
        let (keep_turns, removed_before, revision, generation) = {
            let view = lock(&session.view);
            if view.running {
                return Err(RpcError::fenced(
                    "session_busy",
                    "Finish the turn before undoing it",
                    &view,
                ));
            }
            let keep = view.history.turns.iter().rposition(|turn| !turn.prompt.trim().is_empty()).unwrap_or(0);
            let before = transcript(&sid, &view.history, Some(&view.authority)).len();
            (keep, before, view.revision, view.generation)
        };
        let request_id = format!("undo:{}", Uuid::new_v4().simple());
        let inner = json!({
            "session_id": sid,
            "request_id": request_id,
            "payload": {"keep_turns": keep_turns},
            "expected_revision": revision,
            "expected_generation": generation,
        });
        self.rewind_committed(&session, &inner, peer).await?;
        let removed_after = {
            let view = lock(&session.view);
            transcript(&sid, &view.history, Some(&view.authority)).len()
        };
        Ok(json!({"removed": removed_before.saturating_sub(removed_after), "undo_hint": Value::Null}))
    }
}
