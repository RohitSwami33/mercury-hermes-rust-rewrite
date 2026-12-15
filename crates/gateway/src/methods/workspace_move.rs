//! `session.workspace.move`: re-home a stored session at a new cwd. The
//! catalog records the move first; a live agent then follows, even while
//! its turn runs, so tools never keep the workspace the session left.
use super::*;

fn not_found(message: &str) -> RpcError {
    RpcError::new(4004, "not_found", message.to_owned())
}

/// `git -C <cwd> <args>` trimmed, `None` when git or the probe fails.
/// The child runs kill-on-drop under the caller's timeout, so an expired
/// probe kills git instead of abandoning it on a blocking thread.
async fn git_probe(cwd: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Upstream's branch probe: the current branch, or the short HEAD when detached.
async fn git_branch(cwd: &std::path::Path) -> Option<String> {
    if let Some(branch) = git_probe(cwd, &["branch", "--show-current"]).await {
        return Some(branch);
    }
    git_probe(cwd, &["rev-parse", "--short", "HEAD"]).await
}

/// Branch and repo root for `cwd`: git can stall on a slow filesystem, so
/// the whole probe is bounded by a timeout that kills the child process
/// and answers `None` past it instead of wedging dispatch.
async fn git_info(cwd: &std::path::Path) -> (Option<String>, Option<String>) {
    let cwd = cwd.to_owned();
    tokio::time::timeout(std::time::Duration::from_secs(5), async move {
        (
            git_branch(&cwd).await,
            git_probe(&cwd, &["rev-parse", "--show-toplevel"]).await,
        )
    })
    .await
    .unwrap_or((None, None))
}

/// The addressed session: `session_id` wins over `session_key`, matching
/// member authorization, and a request carrying both names for different
/// chats is refused rather than resolved by precedence.
pub(super) fn session_address(params: &Value, missing: &str) -> std::result::Result<String, RpcError> {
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

/// Absolute-path validation shared with `session.cwd.set` and with
/// member authorization's destination resolution (`normalize_cwd`).
pub(super) fn workspace_target(params: &Value) -> std::result::Result<std::path::PathBuf, RpcError> {
    normalize_cwd(required_string(params, "cwd")?)
}

fn settings_at_workspace(mut settings: Settings, cwd: &std::path::Path) -> Settings {
    settings.cwd = Some(cwd.to_owned());
    settings.cwd_explicit = true;
    settings.metadata_revision += 1;
    if let Some(policy) = &mut settings.shell_policy {
        policy.cwd = cwd.to_owned();
    }
    settings
}

impl Shared {
    /// Recheck policy on the exact project that the catalog write will pin.
    pub(super) fn authorize_workspace_destination(
        &self,
        peer: &Peer,
        cwd: &std::path::Path,
        actions: &[&str],
    ) -> std::result::Result<Option<String>, RpcError> {
        let Some(actor) = &peer.member else { return Ok(None) };
        let project = self.library.projects().map_err(RpcError::internal)?
            .into_iter().find(|project| project.folder_list().iter().any(|folder| folder.path == cwd))
            .ok_or_else(crate::teams::denied)?;
        let scope = crate::teams::resource_scope(
            actor.profile(), reliquary_governance::ScopeKind::Project, &project.id,
        );
        self.member_scope_access(actor, scope, actions)?;
        Ok(Some(project.id))
    }

    /// `session.workspace.move`: re-home a stored session at a new cwd. The
    /// catalog records the move first; a live agent then follows, even while
    /// its turn runs, so tools never keep the workspace the session left.
    pub(super) async fn session_workspace_move(
        self: &Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let target = session_address(params, "session_key required")?;
        let cwd = workspace_target(params)?;
        let expected = self.authorize_workspace_destination(peer, &cwd, &["set_session_cwd"])?;
        self.move_session_to_workspace(target, cwd, peer, expected).await
    }

    /// Rehome an explicitly addressed chat or the child just created by a stored branch.
    /// A member's destination was authorized against a pinned project ID.
    pub(super) async fn move_session_to_workspace(
        self: &Arc<Self>,
        target: String,
        cwd: std::path::PathBuf,
        peer: &Peer,
        expected_project: Option<String>,
    ) -> RpcResult {
        let library = self.library.clone();
        let target_for_store = target.clone();
        let stored = blocking(move || {
            library.resolve_session_id(&target_for_store)?
                .map(|id| library.session(&id))
                .transpose()
        }).await?;
        if let Some(actor) = &peer.member {
            let source = stored.as_ref().ok_or_else(crate::teams::denied)?;
            self.authorize_member_session(actor, source, &["set_session_cwd"])?;
        }
        let (branch, root) = git_info(&cwd).await;
        // Serialize with session open: a stored-only chat's settings must move
        // with its catalog record before anyone can reopen its old explicit cwd.
        let sessions = self.sessions.lock().await;
        let live = sessions.get(stored.as_ref().map_or(&target, |summary| &summary.id)).cloned();
        let moved = if let Some(original) = stored {
            let library = self.library.clone();
            let cwd = cwd.clone();
            let stored_only = live.is_none();
            Some(blocking(move || {
                let saved = stored_only.then(|| Settings::read(&original.directory)).transpose()?
                    .map(|settings| settings_at_workspace(settings, &cwd));
                let moved = match expected_project {
                    Some(expected) => library.move_session_workspace_checked(&original.id, &cwd, &expected)?,
                    None => library.move_session_workspace(&original.id, &cwd)?,
                };
                if let Some(saved) = saved
                    && let Err(error) = saved.save(&moved.directory)
                {
                    library.move_session(&original.id, original.project_id.as_deref())
                        .with_context(|| format!("Could not restore the previous project after saving the workspace failed: {error:#}"))?;
                    return Err(error);
                }
                Ok(moved)
            }).await?)
        } else if live.is_none() {
            return Err(not_found("session not found"));
        } else {
            None
        };
        drop(sessions);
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
                let saved = settings_at_workspace(settings.clone(), &cwd);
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
}
