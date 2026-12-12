use super::*;

impl Shared {
    pub(super) async fn onboarding_state(&self, params: &Value) -> RpcResult {
        let assume_fresh = params["assume_fresh"].as_bool().unwrap_or(false);
        let eligible = self.onboarding_eligible();
        let root = self.library.root().to_owned();
        let state = blocking(move || Onboarding::load(&root)).await?;
        Ok(state.view(eligible, assume_fresh))
    }

    pub(super) async fn onboarding_set_run(&self, params: &Value) -> RpcResult {
        let run = params.get("run").and_then(Value::as_bool)
            .ok_or_else(|| RpcError::invalid("onboarding.set_run requires a boolean 'run'"))?;
        let step = optional_string(params, "step")?.map(str::to_owned);
        if step.as_deref().is_some_and(|step| !mercury_engine::onboarding::STEPS.contains(&step)) {
            return Err(RpcError::invalid("Unknown setup step"));
        }
        let mark_offered = params["mark_profile_offered"].as_bool().unwrap_or(false);
        let sessionless = params["sessionless"].as_bool().unwrap_or(false);
        let restart = params["restart"].as_bool().unwrap_or(false);
        let eligible = self.onboarding_eligible();
        let root = self.library.root().to_owned();
        let state = blocking(move || Onboarding::set_run(&root, run, step.as_deref(), mark_offered, sessionless, restart)).await?;
        Ok(state.view(eligible, false))
    }

    pub(super) async fn onboarding_start(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        // Two windows pressing start at once get one chat and one run.
        static START_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
            std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
        let _start_guard = START_LOCK.lock().await;
        let rerun = params["rerun"].as_bool().unwrap_or(false);
        let fresh_launch = params["fresh_launch"].as_bool().unwrap_or(false);
        let root = self.library.root().to_owned();
        let open = blocking({ let root = root.clone(); move || Onboarding::load(&root) }).await?;
        if open.session_id.is_some() && !rerun && !fresh_launch {
            let sid = open.session_id.clone().unwrap_or_default();
            // Reopen the chat so the client attaches to a live session.
            self.resume(&json!({"session_id":sid}), peer).await?;
            return Ok(json!({"session_id":sid,"stored_session_id":sid,"resumed":true,"run_id":open.run_id}));
        }
        // A new run claims the welcome trial before its chat exists,
        // so a refused claim leaves no guest and no chat. A rerun
        // never claims: it runs on the configured model.
        if !rerun && self.provider().validate().is_err() {
            let install = self.free_tier_install();
            let tier = FreeTier::local().map_err(RpcError::internal)?;
            if !tier.active() {
                if tier.blocker(install).is_some() {
                    return Err(RpcError::new(5080, "no_model_for_onboarding", "The welcome trial is not available here, and no provider is set up."));
                }
                match tier.claim(install, false).await {
                    Ok(_) if tier.active() => {}
                    Ok(_) => return Err(RpcError::new(5080, "no_model_for_onboarding", "The welcome trial is not available here, and no provider is set up.")),
                    Err(error) => match error.downcast::<free_tier::Failure>() {
                        Ok(failure) => return Err(RpcError::new(5079, "welcome_trial_not_claimed", failure.error)),
                        Err(error) => return Err(RpcError::internal(error)),
                    },
                }
            }
        }
        let created = self.create(&json!({"title":"Welcome","source":"desktop"}), peer).await?;
        let sid = created["session_id"].as_str()
            .ok_or_else(|| RpcError::internal("The onboarding chat has no session id"))?.to_owned();
        let run_id = new_id();
        let (state, created_run) = blocking({ let root = root.clone(); let sid = sid.clone(); move || Onboarding::begin_run(&root, &sid, &run_id, rerun || fresh_launch) }).await?;
        Ok(json!({"session_id":sid,"stored_session_id":sid,"resumed":!created_run,"run_id":state.run_id}))
    }

    pub(super) async fn onboarding_skip(&self, params: &Value) -> RpcResult {
        let id = optional_string(params, "session_id")?.or(optional_string(params, "session_key")?)
            .ok_or_else(|| RpcError::invalid("session_id is required"))?.to_owned();
        let root = self.library.root().to_owned();
        let skipped = blocking(move || Onboarding::skip(&root, Some(&id))).await?;
        Ok(json!({"skipped":skipped}))
    }


    /// Whether a first chat can run here: a provider is configured, or the
    /// welcome trial carries inference or can still be claimed on this machine.
    fn onboarding_eligible(&self) -> bool {
        if self.provider().validate().is_ok() {
            return true;
        }
        let install = self.free_tier_install();
        FreeTier::local().is_ok_and(|tier| tier.active() || tier.blocker(install).is_none())
    }
}
