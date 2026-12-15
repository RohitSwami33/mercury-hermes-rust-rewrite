use super::*;

impl Shared {
    pub(super) async fn activate_import(
        self: &Arc<Self>,
        params: &Value,
        deliver: &str,
    ) -> RpcResult {
        if required_string(params, "profile_id")? != self.profile_id {
            return Err(RpcError::invalid("Choose a routine in this profile"));
        }
        self.require_admission()?;
        let id = required_string(params, "job_id")?.to_owned();
        let revision = params["definition_revision"]
            .as_u64()
            .ok_or_else(|| RpcError::invalid("Review the current routine revision"))?;
        let model = required_string(params, "model")?;
        let provider = self.provider();
        if provider.model != model
            || provider.base_url != required_string(params, "base_url")?
            || provider.api_key.trim().is_empty()
            || !provider.kind.is_auto()
        {
            return Err(RpcError::invalid(
                "Select the intended model and sign in to its API-key endpoint first",
            ));
        }
        if required_string(params, "deliver")? != deliver
            || !matches!(deliver, "local" | "inbox") && !deliver.starts_with("channel:")
        {
            return Err(RpcError::invalid(
                "Select a local, Inbox or approved channel destination",
            ));
        }
        let job = self
            .scheduler
            .jobs()
            .map_err(RpcError::internal)?
            .into_iter()
            .find(|job| job.id == id);
        if !job.is_some_and(|job| {
            job.import_review_pending() && job.definition_revision == revision && !job.enabled
        }) {
            return Err(RpcError::invalid("Review the current paused import first"));
        }
        let catalog = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mercury_engine::models::discover(provider.clone()),
        )
        .await;
        if !matches!(catalog, Ok(Ok(models)) if models.iter().any(|entry| entry.id == model && entry.is_chat() && !entry.group_only))
        {
            return Err(RpcError::invalid(
                "Sign in again and confirm that the endpoint offers the selected model",
            ));
        }
        let shared = self.clone();
        let deliver = deliver.to_owned();
        let result = tokio::task::spawn_blocking(move || -> RpcResult {
            let _guard = lock(&shared.admissions);
            shared.require_admission()?;
            if provider != shared.provider() {
                return Err(RpcError::invalid(
                    "The selected provider changed during review",
                ));
            }
            // A saved profile default takes precedence over provider.set for
            // scheduled work. Check it under the same lock as activation.
            if shared.profile_model().config != provider {
                return Err(RpcError::invalid(
                    "The scheduler uses a different profile default. Match the reviewed endpoint and model before activating this routine",
                ));
            }
            if let Some(route) = deliver.strip_prefix("channel:")
                && !shared
                    .messaging
                    .authorized_route(route)
                    .map_err(RpcError::internal)?
            {
                return Err(RpcError::invalid(
                    "Choose an active channel in this profile",
                ));
            }
            let job = shared
                .scheduler
                .activate_import(&id, revision, &provider, &deliver, chrono::Utc::now())
                .map_err(|err| RpcError::invalid(err.to_string()))?;
            Ok(json!({"success":true,"job_id":id,"job":cron_job_row(&job)}))
        })
        .await
        .map_err(RpcError::internal)??;
        self.scheduler_notify.notify_one();
        Ok(result)
    }
}
