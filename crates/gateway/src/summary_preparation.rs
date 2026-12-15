//! A summary is optional work owned by the last completed operator receipt.
//! Never hold a session lock across a model request or delay turn completion.
use super::*;

impl Shared {
    pub(super) fn schedule_summary(
        self: &Arc<Self>,
        session: &Arc<LiveSession>,
        admission: &Receipt,
        work: mercury_engine::SummaryPreparation,
        cancel: CancellationToken,
    ) {
        if !matches!(admission.actor, Some(EffectActor::Operator { .. }))
            || admission.unattended
            || admission.group.is_some()
            || admission.member_turn.is_some()
            || admission.channel.is_some()
            || admission.peer_admission.is_some()
            || admission.loop_occurrence.is_some()
        {
            return;
        }
        let id = admission.id.clone();
        let revision = lock(&session.view).revision;
        let session = Arc::clone(session);
        let shutdown = self.shutdown.clone();
        let paused = self.admission_paused.clone();
        self.gateway_tasks.spawn(async move {
            let authorized = |config: &Config| {
                let summary = lock(&session.summary);
                let settings = lock(&session.settings);
                let current = lock(&session.config);
                let view = lock(&session.view);
                operator_conversation(&summary, &settings)
                    && *current == *config
                    && !view.running
                    && view.revision == revision
                    && view.authority.allows_background()
                    && view.authority.receipts.back().is_some_and(|last| {
                        last.id == id && last.outcome.as_deref() == Some("complete")
                    })
                    && view
                        .authority
                        .receipts
                        .iter()
                        .all(|r| r.status == "terminal")
                    && !paused.is_cancelled()
                    && !shutdown.is_cancelled()
            };
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {},
                _ = paused.cancelled() => {},
                _ = work.run(cancel, authorized) => {},
            }
        });
    }
}
