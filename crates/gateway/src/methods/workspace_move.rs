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

/// Absolute-path validation shared with `session.cwd.set` and with
/// member authorization's destination resolution (`normalize_cwd`).
fn workspace_target(params: &Value) -> std::result::Result<std::path::PathBuf, RpcError> {
    normalize_cwd(required_string(params, "cwd")?)
}

impl Shared {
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
        // Resolve the addressed chat before any await: dispatch pre-auth
        // resolved the same name moments ago, and resolving only after the
        // git probe would let a rename in between switch the move's target
        // (a title is a name, not an identity).
        let library = self.library.clone();
        let target_for_store = target.clone();
        let stored = blocking(move || Ok(library.resolve_session_id(&target_for_store)?)).await?;
        // A draft has no row yet in upstream; Mercury drafts do, but a live
        // session without a catalog row still takes the live re-home below.
        let live_first = {
            let sessions = self.sessions.lock().await;
            match &stored {
                Some(id) => sessions.get(id).cloned(),
                None => sessions.get(&target).cloned(),
            }
        };
        let live_id = live_first.as_ref().map(|session| lock(&session.summary).id.clone());
        // Pin the destination project dispatch pre-auth authorized. The
        // git probe below awaits, and the checked catalog move revalidates
        // under the catalog lock, so a destination deleted and recreated
        // (new project id) in either window cannot inherit the old
        // scope's authorization.
        let expected_project: Option<String> = if peer.member.is_some() {
            let library = self.library.clone();
            let cwd_pin = cwd.clone();
            let found = blocking(move || {
                Ok(library
                    .projects()?
                    .into_iter()
                    .find(|project| project.path == cwd_pin)
                    .map(|project| project.id))
            })
            .await?;
            Some(found.ok_or_else(crate::teams::denied)?)
        } else {
            None
        };
        let (branch, root) = git_info(&cwd).await;
        if let Some(expected) = &expected_project {
            let library = self.library.clone();
            let cwd_pin = cwd.clone();
            let current = blocking(move || {
                Ok(library
                    .projects()?
                    .into_iter()
                    .find(|project| project.path == cwd_pin)
                    .map(|project| project.id))
            })
            .await?;
            if current.as_deref() != Some(expected.as_str()) {
                return Err(crate::teams::denied());
            }
        }
        let cwd_for_store = cwd.clone();
        let moved = match &stored {
            Some(id) => {
                let library = self.library.clone();
                let id = id.clone();
                let cwd = cwd_for_store.clone();
                let moved = match &expected_project {
                    Some(expected) => {
                        let expected = expected.clone();
                        blocking(move || library.move_session_workspace_checked(&id, &cwd, &expected)).await?
                    }
                    None => blocking(move || library.move_session_workspace(&id, &cwd)).await?,
                };
                Some(moved)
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
}
