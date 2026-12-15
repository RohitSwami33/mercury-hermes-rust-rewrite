//! A round can ask the provider for a first checkpoint and still need the
//! usual local limits. Only a replayable checkpoint can replace those limits.
use crate::{Session, SessionInput, TurnControls, provider::Provider};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TurnCompaction {
    Local,
    Replay,
}

impl TurnCompaction {
    pub(super) fn begin(
        session: &Session,
        input: SessionInput,
        controls: &TurnControls,
        provider: &mut Provider,
        budget: usize,
    ) -> Self {
        let eligible = session.settings.subscription_compaction
            && input == SessionInput::Native
            && !session.child
            && !session.scheduled
            && !controls.unattended
            && !controls.volatile_history
            && session.bot_chat.is_none();
        provider.configure_compaction(eligible, budget);
        if provider.can_replay_checkpoint(&session.history) {
            Self::Replay
        } else {
            Self::Local
        }
    }

    pub(super) fn needs_summary(self, size: usize, budget: usize) -> bool {
        self == Self::Local && size > budget
    }

    /// A first request planned for replay must refit if the checkpoint
    /// disappears. The retry already carries the readable transcript.
    pub(super) fn requires_checkpoint(self, retried: bool) -> bool {
        self == Self::Replay && !retried
    }

    /// A retry may use a different route. An opt-out may arrive between
    /// preparing the round and sending it. Both need the readable transcript.
    pub(super) fn for_request(self, provider: &mut Provider, enabled: bool, retried: bool) -> Self {
        if retried || !enabled {
            provider.configure_compaction(false, 0);
            Self::Local
        } else {
            self
        }
    }
}

impl Session {
    pub(super) async fn refit_checkpoint(
        &mut self,
        reason: crate::provider::RefitRequired,
        route: &mut Option<String>,
        index: usize,
        provider: &mut Provider,
        messages: &mut Vec<serde_json::Value>,
        tools: &[serde_json::Value],
        budget: usize,
        events: &async_channel::Sender<crate::Event>,
        defer: bool,
    ) -> anyhow::Result<()> {
        if let crate::provider::RefitRequired::Rejected = reason {
            provider.reject_compaction(&mut self.history, route.as_deref());
        }
        *route = None;
        provider.configure_compaction(false, 0);
        crate::provider::clear_replay(messages);
        crate::context::shorten_tool_results(messages, tools, budget);
        if TurnCompaction::Local.needs_summary(crate::context::estimate(messages, tools), budget) {
            self.fit_model_messages(
                index, provider, messages, tools, budget, None, events, defer,
            )
            .await?;
        }
        anyhow::ensure!(
            crate::context::estimate(messages, tools) <= budget,
            "The readable turn exceeds the context budget after losing checkpoint replay"
        );
        Ok(())
    }
}
