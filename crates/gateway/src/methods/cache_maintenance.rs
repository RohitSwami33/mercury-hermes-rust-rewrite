use super::*;

impl Shared {
    pub(super) async fn keep_cache_alive(
        self: &Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        if !peer.local_native || peer.member.is_some() {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "Cache maintenance needs the private profile client",
            ));
        }
        let session = self.attached(params, peer).await?;
        let mut engine = session
            .engine
            .try_lock()
            .map_err(|_| RpcError::new(4001, "session_busy", "Wait for the current response"))?;
        let (config, options) = {
            let _guard = lock(&self.admissions);
            self.require_admission()?;
            if lock(&session.summary).archived {
                return Err(RpcError::new(
                    4001,
                    "session_archived",
                    "Restore this conversation first",
                ));
            }
            let view = lock(&session.view);
            view.authority.route.require_unhosted_maintenance()?;
            require_idle_context(&view)?;
            drop(view);
            (
                lock(&session.config).clone(),
                lock(&session.settings).generation_options.clone(),
            )
        };
        let result = engine
            .keep_prompt_cache_alive(config, options)
            .await
            .map_err(RpcError::internal)?;
        if result["sent"] == true {
            self.emit(
                &session,
                "session.usage",
                json!({"usage":result["usage"],"latest":true,"keep_alive":true}),
            );
        }
        Ok(result)
    }
}

pub(super) fn counts(history: &History, count_calls: bool) -> (usize, usize, usize, usize, u32) {
    let summary = history.active_summary();
    let through = summary.map_or(0, |s| s.through);
    let mut messages = 0;
    let mut results = 0;
    for turn in &history.turns[through..] {
        messages += tokens(turn.prompt.len() + turn.context.len());
        for entry in &turn.entries {
            match entry {
                Entry::User { text } | Entry::Assistant { text, .. } => {
                    messages += tokens(text.len())
                }
                Entry::Tool { result, .. } => results += tokens(result.len()),
            }
        }
    }
    let calls = if count_calls {
        history
            .turns
            .iter()
            .flat_map(|t| &t.entries)
            .filter(|entry| matches!(entry, Entry::Assistant { .. }))
            .count()
    } else {
        0
    };
    (
        summary.map_or(0, |s| tokens(s.text.len())),
        messages,
        results,
        calls,
        summary.map_or(0, |s| s.compressions.max(1)),
    )
}
