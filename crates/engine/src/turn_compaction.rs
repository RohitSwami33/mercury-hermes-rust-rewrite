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
