use super::*;

/// Opening constants live in the engine record (`OPENING_PROMPT` and
/// `OPENING_GREETING`); the gateway only seeds them into a fresh chat.
use mercury_engine::onboarding::{OPENING_GREETING, OPENING_PROMPT};

impl Shared {
    /// `onboarding.state`: the sessionless answer carries only the due flag,
    /// the local-backend eligibility, and guide progress; the classic answer
    /// also carries the open run. Eligibility is the local-backend signal
    /// (`local_native`, the private local client's grant, Mercury's
    /// equivalent of the stock local-Desktop check) AND-ed with whether a
    /// first chat can run here. Mercury has no boot-latch or install-state
    /// probe, so an unset due flag still answers from `assume_fresh` alone
    /// (see the engine record's module docs).
    pub(super) async fn onboarding_state(&self, params: &Value, peer: &Peer) -> RpcResult {
        let assume_fresh = params["assume_fresh"].as_bool().unwrap_or(false);
        let sessionless = params["sessionless"].as_bool().unwrap_or(false);
        let root = self.library.root().to_owned();
        let state = blocking(move || Onboarding::load(&root)).await?;
        if sessionless {
            Ok(state.view_sessionless(peer.local_native, assume_fresh))
        } else {
            let eligible = peer.local_native && self.onboarding_eligible();
            Ok(state.view(eligible, assume_fresh))
        }
    }

    /// `onboarding.set_run`: step and restart are forwarded only on the
    /// sessionless lane, as the stock handler forwards them; a classic call
    /// naming them ignores both (and never fails on an unknown step).
    pub(super) async fn onboarding_set_run(&self, params: &Value, peer: &Peer) -> RpcResult {
        let run = params.get("run").and_then(Value::as_bool)
            .ok_or_else(|| RpcError::invalid("onboarding.set_run requires a boolean 'run'"))?;
        let sessionless = params["sessionless"].as_bool().unwrap_or(false);
        let step = if sessionless {
            let step = optional_string(params, "step")?.map(str::to_owned);
            if step.as_deref().is_some_and(|step| !mercury_engine::onboarding::STEPS.contains(&step)) {
                return Err(RpcError::invalid("Unknown setup step"));
            }
            step
        } else {
            None
        };
        let mark_offered = params["mark_profile_offered"].as_bool().unwrap_or(false);
        let restart = sessionless && params["restart"].as_bool().unwrap_or(false);
        let root = self.library.root().to_owned();
        let state = blocking(move || Onboarding::set_run(&root, run, step.as_deref(), mark_offered, sessionless, restart)).await?;
        if sessionless {
            Ok(state.view_sessionless(peer.local_native, false))
        } else {
            let eligible = peer.local_native && self.onboarding_eligible();
            Ok(state.view(eligible, false))
        }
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
        let mut replaced = open.session_id.clone().map(|sid| (sid, open.run_id.clone().unwrap_or_default()));
        if !rerun && !fresh_launch && let Some((sid, run_id)) = &replaced {
            // Reopen the chat so the client attaches to a live session. A
            // pointer to a deleted chat falls through to a fresh run below
            // instead of wedging every later start on the dead resume.
            match self.resume(&json!({"session_id":sid}), peer).await {
                Ok(_) => {
                    self.seed_opening_turn(sid).await?;
                    return Ok(json!({"session_id":sid,"stored_session_id":sid,"resumed":true,"run_id":run_id}));
                }
                Err(error) if error.code == 4004 => {
                    let root = root.clone();
                    let sid = sid.clone();
                    blocking(move || Onboarding::clear_open_run(&root, &sid)).await?;
                    replaced = None;
                }
                Err(error) => return Err(error),
            }
        }
        self.start_fresh_run(peer, rerun, fresh_launch, replaced, &root,
            |root, sid, run_id| Onboarding::begin_run(root, sid, run_id, true)).await
    }

    /// Open a fresh run: persist the due intent before the trial claim (so a
    /// crash after the claim still opens onboarding next launch, as the
    /// stock claim-before-run order does), claim the trial, create the chat,
    /// then record the run on it. A refused claim leaves no guest and no
    /// chat; a failed create leaves the intent on disk for the next start;
    /// a failed run record deletes the just-created chat, so no orphan
    /// remains. `begin` is the run-record write, injectable so the orphan
    /// cleanup is testable against a failing record.
    pub(super) async fn start_fresh_run<F>(
        self: &Arc<Self>,
        peer: &Peer,
        rerun: bool,
        fresh_launch: bool,
        replaced: Option<(String, String)>,
        root: &std::path::Path,
        begin: F,
    ) -> RpcResult
    where
        F: Fn(&std::path::Path, &str, &str) -> anyhow::Result<(Onboarding, bool)> + Send + Sync + 'static,
    {
        let root = root.to_owned();
        blocking({ let root = root.clone(); move || Onboarding::set_run(&root, true, None, false, false, false) }).await?;
        // A rerun never claims: it runs on the configured model.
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
        let begin = std::sync::Arc::new(begin);
        let (state, _) = match blocking({
            let root = root.clone();
            let sid = sid.clone();
            let run_id = run_id.clone();
            move || begin(&root, &sid, &run_id)
        }).await {
            Ok(record) => record,
            Err(error) => {
                // No orphan: the chat whose run could not be recorded goes.
                self.delete_onboarding_chat(&sid, peer).await;
                return Err(error);
            }
        };
        // One open run at a time: the replaced run ends (and a fresh launch
        // discards its unfinished chat) after the new record is open, so the
        // due flag never closes in between.
        if let Some((old_sid, old_run_id)) = replaced && old_sid != sid {
            let outcome = if fresh_launch { "deleted" } else { "replaced" };
            self.emit_onboarding_ended(&old_sid, &old_run_id, outcome).await;
            if fresh_launch {
                self.delete_onboarding_chat(&old_sid, peer).await;
            }
        }
        self.seed_opening_turn(&sid).await?;
        Ok(json!({"session_id":sid,"stored_session_id":sid,"resumed":false,"run_id":state.run_id}))
    }

    /// Delete one onboarding chat through the catalog path, archiving first
    /// as `session.delete` does. A live idle copy is evicted first, as the
    /// stock fresh-launch discard closes chats before deleting them. Best
    /// effort: the caller has already failed or is discarding a replaced run.
    async fn delete_onboarding_chat(self: &Arc<Self>, id: &str, peer: &Peer) {
        {
            let mut sessions = self.sessions.lock().await;
            if let Some(live) = sessions.get(id).cloned() {
                let viewers: Vec<Peer> = lock(&live.peers).values().cloned().collect();
                for viewer in viewers {
                    viewer.unsubscribe(&live, id);
                }
                if Arc::strong_count(&live) == 2 && Self::detached_idle(&live) {
                    sessions.remove(id);
                }
            }
        }
        if self.library.session(id).is_ok_and(|summary| !summary.archived) {
            let _ = self.catalog_edit("catalog.session.set", &json!({"session_id":id,"archived":true}), peer).await;
        }
        let _ = self.catalog_edit("catalog.session.delete", &json!({"session_id":id}), peer).await;
    }

    /// Announce a run's end on its own session's event stream, in the stock
    /// `{run_id, stored_session_id, outcome}` shape. Mercury has no global
    /// broadcast bus, so windows showing another chat do not hear it.
    async fn emit_onboarding_ended(&self, sid: &str, run_id: &str, outcome: &str) {
        let live = { self.sessions.lock().await.get(sid).cloned() };
        if let Some(session) = live {
            let id = lock(&session.summary).id.clone();
            let mut view = lock(&session.view);
            self.emit_scoped_locked(&session, &id, &mut view, "onboarding.ended",
                json!({"run_id":run_id,"stored_session_id":sid,"outcome":outcome}),
                EventScope::Session);
        }
    }

    /// Seed the opening exchange into an onboarding chat that has no turns
    /// yet (a fresh creation, or a resume after a restart between start and
    /// the first turn), through the same history commit a compression uses.
    /// The stock gateway submits the opening as a hidden user turn and
    /// drives beats through setup cards; Mercury's `prompt.submit` refuses
    /// a display kind and there is no card tool, so the opening prompt and
    /// the scripted greeting land as the first history turn instead, and
    /// the beats run as plain text. Exact hidden-turn semantics are not
    /// available in Mercury plumbing.
    pub(super) async fn seed_opening_turn(self: &Arc<Self>, sid: &str) -> std::result::Result<(), RpcError> {
        let session = self.session(sid).await?;
        let model = lock(&session.config).model.clone();
        let (history, authority) = {
            let view = lock(&session.view);
            if !view.history.turns.is_empty() {
                return Ok(());
            }
            let mut history = view.history.clone();
            history.turns.push(mercury_engine::Turn {
                message_times: vec![],
                context: String::new(),
                attachments: vec![],
                prompt: OPENING_PROMPT.to_owned(),
                model,
                entries: vec![mercury_engine::Entry::Assistant {
                    text: OPENING_GREETING.to_owned(),
                    calls: vec![],
                    continuation: None,
                }],
                status: mercury_engine::Status::Complete,
            });
            (history, view.authority.clone())
        };
        let mut engine = session.engine.lock().await;
        let _order = self.catalog_edits.lock().await;
        let _admissions = lock(&self.admissions);
        let authority = serde_json::to_value(&authority).map_err(RpcError::internal)?;
        session.writer.commit(Some(&history), &authority).map_err(RpcError::internal)?;
        engine.accept_committed_history(history.clone());
        drop(engine);
        let mut view = lock(&session.view);
        if view.history.turns.is_empty() {
            view.history = history;
            view.revision += 1;
        }
        Ok(())
    }

    /// `onboarding.skip`: resolve the live session first. An unknown or
    /// deleted id, or a live chat whose run is not the open one, answers
    /// `skipped:false` and changes nothing; only the open run's own chat
    /// ends the guide, announced as `onboarding.ended` on that session.
    /// (The stock gateway RPC-errors on an id with no live session; Mercury
    /// answers the settled-false shape instead, so a stale Skip press after
    /// a delete is harmless.)
    pub(super) async fn onboarding_skip(self: &Arc<Self>, params: &Value) -> RpcResult {
        let id = optional_string(params, "session_id")?.or(optional_string(params, "session_key")?)
            .ok_or_else(|| RpcError::invalid("session_id is required"))?.to_owned();
        let live = { self.sessions.lock().await.get(&id).cloned() };
        let Some(session) = live else {
            return Ok(json!({"skipped":false}));
        };
        let root = self.library.root().to_owned();
        let prior_run_id = blocking({ let root = root.clone(); move || Onboarding::load(&root) }).await?
            .run_id.unwrap_or_default();
        let skipped = blocking({ let id = id.clone(); move || Onboarding::skip(&root, Some(&id)) }).await?;
        if skipped {
            let sid = lock(&session.summary).id.clone();
            let mut view = lock(&session.view);
            self.emit_scoped_locked(&session, &sid, &mut view, "onboarding.ended",
                json!({"run_id":prior_run_id,"stored_session_id":id,"outcome":"skipped"}),
                EventScope::Session);
        }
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
