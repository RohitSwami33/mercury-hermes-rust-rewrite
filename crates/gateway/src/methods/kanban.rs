use super::*;

fn kanban_rpc_error(error: mercury_library::kanban::KanbanError) -> RpcError {
    use mercury_library::kanban::KanbanError;
    match error {
        KanbanError::InvalidSlug(message) | KanbanError::InvalidClaim(message) => {
            RpcError::new(4001, "invalid_kanban_claim", message)
        }
        KanbanError::StaleClaim(message) => RpcError::new(4001, "stale_kanban_claim", message),
        KanbanError::Storage(message) => RpcError::internal(message),
    }
}

/// Upstream submits exactly `work kanban task <id>` and injects the card context
/// into the worker separately. Mercury has no injected worker context, so the
/// card title and body ride inline after that line.
fn kanban_prompt(task_id: &str, title: &str, body: Option<&str>) -> String {
    let mut prompt = format!("work kanban task {task_id}\n\n{title}");
    if let Some(body) = body.map(str::trim).filter(|body| !body.is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(body);
    }
    prompt
}

/// Filter a Mercury receipt to the exact upstream `AdmissionStatus` keys
/// (`KanbanRunResult` allows no others, and its `ref` is profile + session only).
fn kanban_receipt(receipt: Value) -> Value {
    json!({
        "admission_id": receipt["admission_id"],
        "ref": {
            "profile_id": receipt["ref"]["profile_id"],
            "session_id": receipt["ref"]["session_id"],
        },
        "sequence": receipt["sequence"],
        "status": receipt["status"],
        "outcome": receipt["outcome"],
        "authority_epoch": receipt["authority_epoch"],
        "execution_generation": receipt["execution_generation"],
    })
}

/// Whether a task assignee names this profile: its name or id (the bare
/// profile's name is `default`), or its directory path, as upstream resolves.
fn kanban_assignee_matches(
    assignee: Option<&str>,
    profile_name: &str,
    profile_id: &str,
    root: &Path,
) -> bool {
    let Some(assignee) = assignee.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    if assignee.eq_ignore_ascii_case(profile_name) || assignee.eq_ignore_ascii_case(profile_id) {
        return true;
    }
    if profile_name == "default" && assignee.eq_ignore_ascii_case("default") {
        return true;
    }
    let path = Path::new(assignee);
    path.is_absolute()
        && std::fs::canonicalize(path)
            .is_ok_and(|resolved| resolved == std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
}

impl Shared {
    /// Settle one admitted claim from its background receipt: watch
    /// `request_id` on `session` until the receipt is terminal, then complete
    /// the stored claim (receipt outcome `complete`) or fail it (any other
    /// terminal outcome). Exactly one tracked watcher per admission; it exits
    /// quietly on shutdown, and claim expiry plus lazy reclaim on the next
    /// claim cover a watcher that never ran. The store CAS makes a second
    /// settler a harmless stale claim.
    fn spawn_kanban_settler(
        self: &Arc<Self>,
        store: mercury_library::kanban::KanbanStore,
        board: String,
        task_id: String,
        run_id: i64,
        claim_lock: String,
        session: Arc<LiveSession>,
        request_id: String,
    ) {
        let shared = self.clone();
        self.gateway_tasks.spawn(async move {
            loop {
                if let Some(receipt) = shared.submission_receipt(&session, &request_id)
                    && receipt["status"] == "terminal"
                {
                    let now = chrono::Utc::now().timestamp();
                    if receipt["outcome"] == "complete" {
                        let _ = store.complete_claim(
                            &board,
                            &task_id,
                            run_id,
                            &claim_lock,
                            &receipt["result"],
                            now,
                        );
                    } else {
                        let reason = receipt["result"]["error"]
                            .as_str()
                            .or_else(|| receipt["result"]["reason"].as_str())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                format!(
                                    "kanban run ended {}",
                                    receipt["outcome"].as_str().unwrap_or("unknown")
                                )
                            });
                        let _ = store.fail_claim(
                            &board, &task_id, run_id, &claim_lock, &reason, now,
                        );
                    }
                    return;
                }
                tokio::select! {
                    biased;
                    _ = shared.shutdown.cancelled() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                }
            }
        });
    }

    /// Upstream `kanban.run` (`session_kanban.run_task`): admit the dispatcher's
    /// current claim on a kanban task into one background session and submit its
    /// finite unattended turn. Native-owner only, gated like `cron.submit`;
    /// upstream also requires `session:create`, which Mercury scoped principals
    /// never hold, so a scoped grant is refused outright. The attempt identity
    /// `kanban:[board,task_id,run_id]` makes a retry return the original session
    /// and receipt; a retry whose claim differs from the recorded admission is
    /// permission_denied. Limits, honestly: only this profile's `kanban.db`
    /// serves (an explicit `db` naming another file is refused), no dispatcher
    /// loop claims new work, and the prompt carries title/body inline (see
    /// `kanban_prompt`). An oversize prompt refuses before any session or
    /// marker is created.
    pub(super) async fn native_kanban_run(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        use mercury_library::kanban::{KanbanStore, request_id_for};
        if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        let allowed = ["board", "task_id", "run_id", "claim_lock", "db"];
        if object.keys().any(|key| !allowed.contains(&key.as_str()))
            || ["board", "task_id", "run_id", "claim_lock"]
                .iter()
                .any(|name| !object.contains_key(*name))
        {
            return Err(RpcError::invalid(
                "board, task_id, run_id, and claim_lock are required; no other parameters are accepted",
            ));
        }
        let required_text = |name: &str| -> Result<String, RpcError> {
            params[name]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| RpcError::invalid(format!("{name} must be a non-empty string")))
        };
        let task_id = required_text("task_id")?;
        let claim_lock = required_text("claim_lock")?;
        let board_raw = required_text("board")?;
        // A float (even integral) or string run_id is a parameter error, as upstream.
        let run_id = params["run_id"]
            .as_i64()
            .filter(|run_id| *run_id > 0)
            .ok_or_else(|| RpcError::invalid("run_id must be a positive integer"))?;
        let db = match params.get("db") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
            _ => return Err(RpcError::invalid("db must be a string")),
        };
        // A malformed slug is an invalid claim upstream (wrapping ValueError),
        // not a parameter-shape error.
        let board =
            mercury_library::kanban::normalize_board_slug(&board_raw).map_err(kanban_rpc_error)?;
        let root = self.library.root().to_owned();
        let store = KanbanStore::for_profile(&root, db.as_deref()).map_err(kanban_rpc_error)?;
        let request_id = request_id_for(&board, &task_id, run_id);
        let now = chrono::Utc::now().timestamp();

        // Saved-attempt retry: the deterministic background session exists and
        // its marker names this exact claim. Return the original receipt; a
        // claim that differs from the recorded one is permission_denied.
        let mut prompt: Option<String> = None;
        let existing = self.library.session_for_request_key(&request_id);
        if let Some(found) = &existing {
            if let Some(saved) = store
                .owner_admission(&task_id, run_id)
                .map_err(kanban_rpc_error)?
            {
                if saved.request_id != request_id
                    || saved.claim_lock.as_deref() != Some(claim_lock.as_str())
                    || saved.session_id != found.id
                {
                    return Err(RpcError::new(
                        4403,
                        "permission_denied",
                        "This claim was admitted under different parameters",
                    ));
                }
                let session = self.session(&found.id).await?;
                if let Some(receipt) = self.submission_receipt(&session, &request_id) {
                    return Ok(json!({
                        "session_id": found.id,
                        "receipt": kanban_receipt(receipt),
                    }));
                }
                // Recorded but never admitted (crash between marker and submit):
                // rebuild and submit below, but only after full revalidation.
                // The marker alone proves nothing about the claim today: since
                // it was recorded the claim may have expired, been reclaimed,
                // or been reassigned to another profile.
                let validated = store
                    .validate_running_claim(
                        &board,
                        &task_id,
                        run_id,
                        &claim_lock,
                        chrono::Utc::now().timestamp(),
                    )
                    .map_err(kanban_rpc_error)?;
                if !kanban_assignee_matches(
                    validated.task.assignee.as_deref(),
                    &self.profile_name,
                    &self.profile_id,
                    &root,
                ) {
                    return Err(RpcError::new(
                        4403,
                        "profile_mismatch",
                        "This task is assigned to another profile",
                    ));
                }
                let text = kanban_prompt(
                    &task_id,
                    &validated.task.title,
                    validated.task.body.as_deref(),
                );
                if text.len() > MAX_PROMPT_BYTES || request_id.len() > 256 {
                    return Err(RpcError::invalid("Kanban task prompt exceeds the prompt limit"));
                }
                prompt = Some(text);
            }
        }

        // Fresh admission, or crash recovery with a session/marker missing:
        // validate the claim, check the assignee, refuse oversize prompts,
        // then create the deterministic session and record the marker (which
        // revalidates inside its transaction) before submitting.
        let recorded = prompt.is_some();
        let summary = match (existing, recorded) {
            (Some(found), true) => found,
            // `recorded` implies a found session, so (None, true) cannot occur;
            // the admission path is the safe fallback for it regardless.
            _ => {
                let validated = store
                    .validate_running_claim(&board, &task_id, run_id, &claim_lock, now)
                    .map_err(kanban_rpc_error)?;
                if !kanban_assignee_matches(
                    validated.task.assignee.as_deref(),
                    &self.profile_name,
                    &self.profile_id,
                    &root,
                ) {
                    return Err(RpcError::new(
                        4403,
                        "profile_mismatch",
                        "This task is assigned to another profile",
                    ));
                }
                let text = kanban_prompt(&task_id, &validated.task.title, validated.task.body.as_deref());
                if text.len() > MAX_PROMPT_BYTES || request_id.len() > 256 {
                    return Err(RpcError::invalid("Kanban task prompt exceeds the prompt limit"));
                }
                let _guard = self.creates.lock().await;
                let _admissions = lock(&self.admissions);
                // Re-sample the clock: the creates-lock wait above is unbounded,
                // and the record transaction revalidates expiry against `now`.
                let now = chrono::Utc::now().timestamp();
                self.require_admission()?;
                let settings = Settings {
                    source: "kanban".into(),
                    ..Default::default()
                };
                let title = format!("Kanban · {}", validated.task.title);
                let summary = self
                    .library
                    .create_background_session(&title, &request_id, |summary| {
                        settings.save(&summary.directory)
                    })
                    .map_err(RpcError::internal)?;
                store
                    .record_owner_admitted(&board, &task_id, run_id, &claim_lock, &summary.id, &request_id, now)
                    .map_err(kanban_rpc_error)?;
                prompt = Some(text);
                summary
            }
        };
        let prompt = prompt
            .ok_or_else(|| RpcError::internal("Kanban admission did not build a prompt"))?;
        let session = self.session(&summary.id).await?;
        let receipt = self
            .submit_background(session.clone(), prompt, request_id.clone(), true, false)
            .await?;
        // One tracked watcher settles the stored claim when this turn ends;
        // a retry that returns the original receipt above already has one.
        self.spawn_kanban_settler(store, board, task_id, run_id, claim_lock, session, request_id);
        Ok(json!({"session_id": summary.id, "receipt": kanban_receipt(receipt)}))
    }
}
