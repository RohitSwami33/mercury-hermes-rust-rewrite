//! `session.workspace.move` commits the catalog and saved cwd before switching
//! the live chat and its member engines to one pre-opened workspace.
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

    /// Pin the catalog observed by a picker, or the one at request admission.
    pub(super) async fn session_workspace_move(
        self: &Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let target = session_address(params, "session_key required")?;
        let cwd = workspace_target(params)?;
        let revision = match params.get("expected_catalog_revision") {
            Some(value) => Some(value.as_i64().ok_or_else(|| RpcError::invalid(
                "expected_catalog_revision must be an integer",
            ))?),
            None => self.library.catalog_revision(),
        };
        let expected = self.authorize_workspace_destination(peer, &cwd, &["set_session_cwd"])?;
        self.move_session_to_workspace(target, cwd, peer, expected, revision).await
    }

    /// Rehome an explicitly addressed chat or the child of a stored branch.
    pub(super) async fn move_session_to_workspace(
        self: &Arc<Self>,
        target: String,
        cwd: PathBuf,
        peer: &Peer,
        expected_project: Option<String>,
        revision: Option<i64>,
    ) -> RpcResult {
        let library = self.library.clone();
        let target_for_store = target.clone();
        let original = blocking(move || {
            library.resolve_session_id(&target_for_store)?
                .map(|id| library.session(&id)).transpose()
        }).await?;
        if let Some(actor) = &peer.member {
            let source = original.as_ref().ok_or_else(crate::teams::denied)?;
            self.authorize_member_session(actor, source, &["set_session_cwd"])?;
        }
        let stored = if let Some(original) = original {
            let live = self.sessions.lock().await.get(&original.id).cloned();
            let metadata = match live {
                Some(session) => lock(&session.settings).metadata_revision,
                None => Settings::read(&original.directory).map_err(RpcError::internal)?.metadata_revision,
            };
            Some(WorkspaceMove { library: self.library.clone(), original, metadata, expected_project, revision })
        } else {
            None
        };
        let (branch, root) = git_info(&cwd).await;
        let id = stored.as_ref().map_or(&target, |plan| &plan.original.id);
        let sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get(id).cloned() {
            // Pin the live writer, but never block other chats on a running turn.
            drop(sessions);
            session.change_workspace(&cwd, false, |previous, saved| {
                if let Some(plan) = stored {
                    return plan.commit(&cwd, previous, saved).map(Some);
                }
                saved.save(&session.dir)?;
                Ok(None)
            }).await?;
            self.emit(&session, "session.info", self.info(&session));
        } else {
            let plan = stored.ok_or_else(|| not_found("session not found"))?;
            let destination = cwd.clone();
            // Exclude local opens while moving. The writer also fences other processes.
            blocking(move || plan.commit_closed(&destination)).await?;
            drop(sessions);
        }
        Ok(json!({"cwd": cwd, "branch": branch, "git_repo_root": root}))
    }
}

struct WorkspaceMove {
    library: mercury_library::Library,
    original: SessionSummary,
    metadata: u64,
    expected_project: Option<String>,
    revision: Option<i64>,
}

impl WorkspaceMove {
    fn commit_closed(&self, cwd: &Path) -> Result<()> {
        let dir = &self.original.directory;
        let (_writer, _) = ConversationWriter::open(dir)?;
        let previous = Settings::read(dir)?;
        let saved = settings_at_workspace(previous.clone(), cwd);
        self.commit(cwd, &previous, &saved)?;
        Ok(())
    }

    fn commit(&self, cwd: &Path, previous: &Settings, saved: &Settings) -> Result<SessionSummary> {
        ensure!(previous.metadata_revision == self.metadata, "The chat changed. Retry the workspace move.");
        let dir = &self.original.directory;
        self.library.move_session_workspace_at(
            &self.original.id, cwd, self.expected_project.as_deref(), self.revision, || {
                let path = dir.join("gateway.json");
                let on_disk = path.is_file().then(|| Settings::read(dir)).transpose()?;
                saved.save(dir)?;
                Ok(move || {
                    if let Some(original) = on_disk {
                        original.save(dir)
                    } else {
                        fs::remove_file(path).map_err(Into::into)
                    }
                })
            },
        )
    }
}

impl LiveSession {
    /// Acquire the engine and member writers in turn order. Once the durable
    /// write succeeds, publishing to every view needs no I/O or await.
    pub(crate) async fn change_workspace(
        &self,
        cwd: &Path,
        require_idle: bool,
        persist: impl FnOnce(&Settings, &Settings) -> Result<Option<SessionSummary>>,
    ) -> std::result::Result<(), RpcError> {
        let mut engine = self.engine.lock().await;
        let mut members = self.member_engines.lock().await;
        let opened = tools::Context::new(cwd)
            .context("The workspace must be an existing folder that Mercury can open")
            .map_err(RpcError::internal)?;
        if opened.workspace_root() != cwd {
            return Err(RpcError::invalid("The workspace changed. Choose it again."));
        }
        let mut summary = lock(&self.summary);
        let mut settings = lock(&self.settings);
        let _config = lock(&self.config);
        let mut view = lock(&self.view);
        if require_idle && view.running {
            return Err(RpcError::fenced(
                "session_busy", "Change the working directory after the turn finishes", &view,
            ));
        }
        let saved = settings_at_workspace(settings.clone(), cwd);
        if let Some(moved) = persist(&settings, &saved).map_err(RpcError::internal)? {
            summary.project_id = moved.project_id;
        }
        engine.adopt_workspace(&opened);
        for variant in members.values_mut() {
            variant.adopt_workspace(&opened);
        }
        *settings = saved;
        view.revision += 1;
        Ok(())
    }
}
