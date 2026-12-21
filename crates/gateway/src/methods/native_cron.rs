use super::*;


impl Shared {
    /// Upstream `cron.submit` admits one firing of a named job under a caller-chosen
    /// `request_id` (idempotent per identity, like `cron.trigger`). Without a
    /// `request_id`, draft fields create a job, validated exactly like a
    /// `cron.manage` create and returned in its row shape.
    pub(super) async fn native_cron_submit(self: &Arc<Self>, params: &Value) -> RpcResult {
        if let Some(request_id) = optional_string(params, "request_id")? {
            let job_id = optional_string(params, "job_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("job_id is required"))?.to_owned();
            // The store caps trigger identities at 200 bytes; refuse here
            // as invalid_params instead of passing the caller's identity
            // through to fail as an internal error.
            if request_id.is_empty() || request_id.len() > 200 {
                return Err(RpcError::invalid("request_id must be between 1 and 200 bytes"));
            }
            if let Some(extra) = params.get("extra_prompt")
                && !extra.is_null() && extra.as_str().is_none()
            {
                return Err(RpcError::invalid("extra_prompt must be a string"));
            }
            let extra_prompt = params["extra_prompt"].as_str().map(str::to_owned);
            let request_id = request_id.to_owned();
            let claim = {
                let _admissions = lock(&self.admissions);
                self.require_admission()?;
                self.scheduler.claim_gateway_now_with_extra(&job_id, &request_id, chrono::Utc::now(), extra_prompt.as_deref()).map_err(cron_rpc_error)?
            };
            self.scheduler_notify.notify_one();
            let run = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let run = self.scheduler.runs(&job_id)?.into_iter()
                        .find(|run| run.id == claim.run.id).context("Run no longer exists")?;
                    if run.gateway_session.is_some() || !run.status.live() {
                        return Ok::<_, anyhow::Error>(run);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.map_err(|_| RpcError::internal("Scheduler has not bound this run yet; retry with the same request_id"))?
                .map_err(cron_rpc_error)?;
            return Ok(json!({"session_id":run.gateway_session,"admission_id":run.id,"run_id":run.id,
                "job_id":job_id,"request_id":request_id,"status":cron_run_status(&run),"job":cron_job_row(&claim.job)}));
        }
        if params.get("prompt").is_none() && params.get("schedule").is_none() && params.get("name").is_none() {
            return Err(RpcError::invalid("job_id and request_id are required to admit a firing, or prompt/schedule to create a job"));
        }
        let deliver = optional_string(params, "deliver")?.unwrap_or("local").to_owned();
        if let Some(route) = deliver.strip_prefix("channel:")
            && !self.messaging.authorized_route(route).map_err(RpcError::internal)?
        {
            return Err(RpcError::invalid("Choose a route on this profile's messaging gateway"));
        }
        let repeat = match &params["repeat"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("repeat must be a whole number of runs up to 4294967295"))?),
        };
        let grace_minutes = match &params["grace_minutes"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("grace_minutes must be a whole number"))?),
        };
        let flag = |name: &str| -> std::result::Result<Option<bool>, RpcError> {
            match &params[name] {
                Value::Null => Ok(None),
                Value::Bool(value) => Ok(Some(*value)),
                _ => Err(RpcError::invalid(format!("{name} must be a boolean"))),
            }
        };
        let draft = cron::Draft {
            deliver,
            name: optional_string(params, "name")?.unwrap_or_default().to_owned(),
            prompt: optional_string(params, "prompt")?.unwrap_or_default().to_owned(),
            schedule: optional_string(params, "schedule")?.unwrap_or("0 9 * * *").to_owned(),
            timezone: optional_string(params, "timezone")?.unwrap_or("UTC").to_owned(),
            workdir: optional_string(params, "workdir")?.map(PathBuf::from),
            model: optional_string(params, "model")?.map(str::to_owned),
            provider: optional_string(params, "provider")?.map(str::to_owned),
            repeat,
            grace_minutes,
            catch_up: flag("catch_up")?,
            paused: flag("paused")?.unwrap_or(false),
            script: optional_string(params, "script")?.unwrap_or_default().to_owned(),
            no_agent: flag("no_agent")?.unwrap_or(false),
            monitor: optional_string(params, "monitor")?.unwrap_or_default().to_owned(),
            required_skills: Vec::new(),
        };
        let draft_id = optional_string(params, "draft_id")?.map(str::to_owned);
        let job = self.create_cron_job(draft, draft_id).await?;
        self.scheduler_notify.notify_one();
        Ok(json!({"job_id":job.id,"id":job.id,"job":cron_job_row(&job)}))
    }

    /// Create a job from a draft. `draft_id` names one paused draft: a repeat of the save answers
    /// with the job the first attempt created, a changed, resumed or deleted one is a conflict, and
    /// a key more than a day old with no job is expired.
    async fn create_cron_job(&self, draft: cron::Draft, draft_id: Option<String>) -> std::result::Result<cron::Job, RpcError> {
        if let Some(key) = &draft_id
            && !(cron::is_draft_key(key) && draft.paused)
        {
            return Err(RpcError::invalid("draft_id must be a lowercase UUIDv7 sent with paused: true"));
        }
        let store = self.scheduler.clone();
        tokio::task::spawn_blocking(move || match draft_id {
            Some(key) => store.create_paused_draft(&key, draft, chrono::Utc::now()),
            None => store.create(draft, chrono::Utc::now()),
        })
        .await
        .map_err(RpcError::internal)?
        .map_err(|error| {
            if error.is::<cron::DraftConflict>() {
                RpcError::new(4090, "draft_conflict", error.to_string())
            } else if error.is::<cron::DraftExpired>() {
                RpcError::new(4100, "draft_expired", error.to_string())
            } else {
                RpcError::internal(error)
            }
        })
    }

    /// Upstream `cron.status` observes one admission (`session_id` + `admission_id`,
    /// here the run id); a bare `job_id` observes the job and its recent runs.
    pub(super) async fn native_cron_status(self: &Arc<Self>, params: &Value) -> RpcResult {
        let admission_id = optional_string(params, "admission_id")?;
        let session_id = optional_string(params, "session_id")?;
        if admission_id.is_some() || session_id.is_some() {
            let admission_id = admission_id.ok_or_else(|| RpcError::invalid("admission_id is required"))?.to_owned();
            let session_id = session_id.ok_or_else(|| RpcError::invalid("session_id is required"))?.to_owned();
            let store = self.scheduler.clone();
            let found = tokio::task::spawn_blocking(move || cron_admission(&store, &admission_id))
                .await.map_err(|_| RpcError::internal("Cron status failed"))?.map_err(cron_rpc_error)?;
            let Some((run, job)) = found else {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            };
            if run.gateway_session.as_deref() != Some(session_id.as_str()) {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            }
            return Ok(cron_status_shape(&run, job.as_ref()));
        }
        let wanted = optional_string(params, "job_id")?
            .ok_or_else(|| RpcError::invalid("job_id, or session_id and admission_id, are required"))?.to_owned();
        let run_id = optional_string(params, "run_id")?.map(str::to_owned);
        let store = self.scheduler.clone();
        let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(cron::Job, Vec<cron::Run>)>> {
            match cron_find_job(&store, &wanted) {
                Ok(job) => {
                    let mut runs = store.runs(&job.id)?;
                    if let Some(id) = run_id { runs.retain(|run| run.id == id); }
                    Ok(Some((job, runs)))
                }
                Err(error) if error.to_string().starts_with("No such job") => Ok(None),
                Err(error) => Err(error),
            }
        }).await.map_err(|_| RpcError::internal("Cron status failed"))?.map_err(cron_rpc_error)?;
        let Some((job, runs)) = found else {
            return Err(RpcError::new(4004, "not_found", "Scheduled job not found"));
        };
        let latest = runs.first();
        Ok(json!({
            "status":latest.map_or("missing", |run| cron_admission_status(&run.status)),
            "result":latest.map_or(Value::Null, cron_upstream_result),
            "job_flags":{}, "progress_at":null,
            "job":cron_job_row(&job), "job_id":job.id, "id":job.id,
            "runs":runs.iter().take(20).map(cron_run_row).collect::<Vec<_>>(),
            "count":runs.len(),
        }))
    }

    /// Upstream `cron.cancel` cancels one queued admission or latches cancellation
    /// on a started one; Mercury's store flag drives both in the scheduler loop.
    /// `run_id`/`admission_id` alone, or a `job_id` cancelling its live runs, are
    /// accepted as the same operation. Terminal runs are unchanged.
    pub(super) async fn native_cron_cancel(self: &Arc<Self>, params: &Value) -> RpcResult {
        let admission_id = optional_string(params, "admission_id")?;
        let session_id = optional_string(params, "session_id")?;
        if session_id.is_some() {
            let admission_id = admission_id.ok_or_else(|| RpcError::invalid("admission_id is required"))?.to_owned();
            let session_id = session_id.unwrap().to_owned();
            let store = self.scheduler.clone();
            let found = tokio::task::spawn_blocking(move || cron_admission(&store, &admission_id))
                .await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
            let Some((run, _)) = found else {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            };
            if run.gateway_session.as_deref() != Some(session_id.as_str()) {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            }
            let store = self.scheduler.clone();
            let run_id = run.id.clone();
            blocking(move || store.cancel(&run_id)).await?;
            self.scheduler_notify.notify_one();
            return Ok(json!({"ok":true}));
        }
        if let Some(run_id) = optional_string(params, "run_id")?.or(admission_id) {
            let run_id = run_id.to_owned();
            let store = self.scheduler.clone();
            let updated = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<cron::Run>> {
                let Some(run) = store.all_runs()?.into_iter().find(|run| run.id == run_id) else {
                    return Ok(None);
                };
                store.cancel(&run.id)?;
                Ok(store.all_runs()?.into_iter().find(|run| run.id == run_id))
            }).await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
            let Some(run) = updated else {
                return Err(RpcError::new(4004, "not_found", "Run not found"));
            };
            self.scheduler_notify.notify_one();
            return Ok(json!({"ok":true,"run_id":run.id,"job_id":run.job_id,
                "status":cron_admission_status(&run.status),"run_status":cron_run_status(&run)}));
        }
        let wanted = optional_string(params, "job_id")?
            .ok_or_else(|| RpcError::invalid("job_id, run_id, or session_id and admission_id, are required"))?.to_owned();
        let store = self.scheduler.clone();
        let cancelled = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(String, Vec<String>)>> {
            match cron_find_job(&store, &wanted) {
                Ok(job) => {
                    let live: Vec<String> = store.runs(&job.id)?.into_iter()
                        .filter(|run| run.status.live()).map(|run| run.id).collect();
                    for run_id in &live {
                        store.cancel(run_id)?;
                    }
                    Ok(Some((job.id, live)))
                }
                Err(error) if error.to_string().starts_with("No such job") => Ok(None),
                Err(error) => Err(error),
            }
        }).await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
        let Some((job_id, run_ids)) = cancelled else {
            return Err(RpcError::new(4004, "not_found", "Scheduled job not found"));
        };
        self.scheduler_notify.notify_one();
        Ok(json!({"ok":true,"job_id":job_id,"cancelled":run_ids.len(),"run_ids":run_ids}))
    }

    /// Upstream `cron.recover` re-observes one firing by its request identity after
    /// a restart, answering `status: "missing"` for a firing never admitted. With
    /// no identity it scans for stuck Running runs and settles those whose chat is
    /// missing or deleted, skipping uncertain admissions exactly like the scheduler.
    pub(super) async fn native_cron_recover(self: &Arc<Self>, params: &Value) -> RpcResult {
        if params.get("job_id").is_some_and(|value| !value.is_null())
            || params.get("request_id").is_some_and(|value| !value.is_null())
        {
            let job_id = optional_string(params, "job_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("job_id is required"))?.to_owned();
            let request_id = optional_string(params, "request_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("request_id is required"))?.to_owned();
            if let Some(extra) = params.get("extra_prompt")
                && !extra.is_null() && extra.as_str().is_none()
            {
                return Err(RpcError::invalid("extra_prompt must be a string"));
            }
            let store = self.scheduler.clone();
            let (job_id_for_find, request_for_find) = (job_id.clone(), request_id.clone());
            let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(cron::Run, Option<cron::Job>)>> {
                let Some(run) = store.all_runs()?.into_iter()
                    .find(|run| run.job_id == job_id_for_find && run.gateway_request_id.as_deref() == Some(request_for_find.as_str()))
                else {
                    return Ok(None);
                };
                let job = match run.gateway_job.as_ref().map(|job| (**job).clone()) {
                    Some(job) => Some(job),
                    None => store.jobs()?.into_iter().find(|job| job.id == run.job_id),
                };
                Ok(Some((run, job)))
            }).await.map_err(|_| RpcError::internal("Cron recover failed"))?.map_err(cron_rpc_error)?;
            let Some((run, job)) = found else {
                return Ok(json!({"status":"missing","result":null}));
            };
            // Upstream recover refuses a firing re-presented with a
            // different extra_prompt than the one admitted.
            let admitted_extra = run.gateway_extra_prompt.as_deref().filter(|extra| !extra.trim().is_empty());
            let presented_extra = params["extra_prompt"].as_str().filter(|extra| !extra.trim().is_empty());
            if admitted_extra != presented_extra {
                return Err(RpcError::new(4001, "admission_conflict", "extra_prompt differs from the admitted firing"));
            }
            self.scheduler_notify.notify_one();
            return Ok(cron_status_shape(&run, job.as_ref()));
        }
        let shared = self.clone();
        let store = self.scheduler.clone();
        let recovery = blocking(move || scheduler::recover_stuck_runs(&shared, &store)).await?;
        self.scheduler_notify.notify_one();
        Ok(json!({"status":"ok","scanned":recovery.scanned,"recovered":recovery.settled.len(),
            "skipped_uncertain":recovery.skipped_uncertain.len(),
            "skipped_active":recovery.skipped_active.len(),
            "settled_run_ids":recovery.settled,"skipped_run_ids":recovery.skipped_uncertain,
            "skipped_active_run_ids":recovery.skipped_active}))
    }

    pub(super) async fn manage_cron(self: &Arc<Self>, params: &Value) -> RpcResult {
        let store = self.scheduler.clone();
        let action = optional_string(params, "action")?.unwrap_or("list").to_owned();
        if matches!(action.as_str(), "arm" | "fire") {
            return self.external_routine(params, action == "arm").await;
        }
        let name = optional_string(params, "name")?.map(str::to_owned);
        let disabled = params["include_disabled"].as_bool().unwrap_or(true);
        let deliver = optional_string(params, "deliver")?.unwrap_or("local");
        if let Some(route) = deliver.strip_prefix("channel:")
            && !self.messaging.authorized_route(route).map_err(RpcError::internal)?
        {
            return Err(RpcError::invalid("Choose a route on this profile's messaging gateway"));
        }
        if action == "activate_import" {
            return self.activate_import(params, deliver).await;
        }
        // A limit that was given but cannot be one is refused, never read as "no limit".
        let repeat = match &params["repeat"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("repeat must be a whole number of runs up to 4294967295"))?),
        };
        let mut draft = cron::Draft {
            deliver: deliver.to_owned(),
            name: name.clone().unwrap_or_default(),
            prompt: optional_string(params, "prompt")?.unwrap_or_default().into(),
            schedule: optional_string(params, "schedule")?.unwrap_or("0 9 * * *").into(),
            repeat,
            ..Default::default()
        };
        if let Some(timezone) = optional_string(params, "timezone")? {
            draft.timezone = timezone.to_owned();
        }
        let shared = self.clone();
        let result = blocking(move || {
            let find = || -> Result<String> {
                let wanted = name.as_deref().context("name is required")?;
                let jobs = store.jobs()?;
                // An ID names one job. A name shared by several is refused rather than guessed.
                if let Some(job) = jobs.iter().find(|job| job.id == wanted) {
                    return Ok(job.id.clone());
                }
                let named: Vec<_> = jobs.iter().filter(|job| job.name == wanted).map(|job| job.id.as_str()).collect();
                match named.as_slice() {
                    [id] => Ok((*id).to_owned()),
                    [] => anyhow::bail!("No such job"),
                    ids => anyhow::bail!("Several jobs are named {wanted}; use one of their IDs: {}", ids.join(", ")),
                }
            };
            let now = chrono::Utc::now();
            let id = match action.as_str() {
                "list" => None,
                "add" | "create" => Some(store.create(draft, now)?.id),
                "pause" => { let id = find()?; store.pause(&id, now)?; Some(id) }
                "resume" => { let id = find()?; store.resume(&id, now)?; Some(id) }
                "remove" | "delete" => { let id = find()?; store.remove(&id)?; Some(id) }
                "run" => {
                    let id = find()?;
                    let _admissions = lock(&shared.admissions);
                    shared.require_admission().map_err(|error| anyhow::Error::msg(error.message))?;
                    store.claim_gateway_now(&id, &new_id(), now)?;
                    Some(id)
                }
                other => anyhow::bail!("Unknown cron action {other}"),
            };
            let jobs: Vec<_> = store.jobs()?.into_iter().filter(|job| disabled || job.enabled).map(|job| cron_job_row(&job)).collect();
            Ok(json!({"success":true,"count":jobs.len(),"jobs":jobs,"job_id":id,"gateway_running":true}))
        }).await?;
        self.scheduler_notify.notify_one();
        Ok(result)
    }

    pub(super) async fn inbox_list(self: &Arc<Self>, params: &Value) -> RpcResult {
        let limit = match &params["limit"] {
            Value::Null => cron::INBOX_LIST_LIMIT,
            value => match value.as_u64() {
                Some(n) if (1..=cron::INBOX_LIST_MAX as u64).contains(&n) => n as usize,
                _ => return Err(RpcError::invalid(format!("limit must be an integer 1..{}", cron::INBOX_LIST_MAX))),
            },
        };
        let offset = match &params["offset"] {
            Value::Null => 0,
            value => match value.as_u64() {
                Some(n) => usize::try_from(n).map_err(|_| RpcError::invalid("offset is out of range"))?,
                None => return Err(RpcError::invalid("offset must be a non-negative integer")),
            },
        };
        let store = self.scheduler.clone();
        blocking(move || {
            let page = store.inbox_page(limit, offset)?;
            Ok(json!({
                "items": page.items,
                "unread_count": page.unread_count,
                "total_count": page.total_count,
                "offset": page.offset,
                "next_offset": page.next_offset,
            }))
        }).await
    }

    pub(super) async fn inbox_read(self: &Arc<Self>, params: &Value) -> RpcResult {
        let id = optional_string(params, "id")?
            .or(optional_string(params, "run_id")?)
            .or(optional_string(params, "session_id")?)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RpcError::invalid("id, run_id, or session_id is required"))?
            .to_owned();
        let read = match &params["read"] {
            Value::Null => true,
            Value::Bool(flag) => *flag,
            _ => return Err(RpcError::invalid("read must be a boolean")),
        };
        let store = self.scheduler.clone();
        let updated = blocking(move || store.set_inbox_read(&id, read, chrono::Utc::now())).await?;
        let Some(item) = updated else {
            return Err(RpcError::new(4404, "not_found", "Inbox item not found in this profile"));
        };
        Ok(json!({
            "id": item.id,
            "run_id": item.run_id,
            "session_id": item.session_id,
            "routine_session_id": item.routine_session_id,
            "unread": item.unread,
            "read_at": item.read_at,
        }))
    }
}
