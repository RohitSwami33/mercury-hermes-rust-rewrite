//! Delegated background submissions and the trusted identity they speak for.
//!
//! A member's result arrives over a Teams ticket, so the receipt records the member and
//! the verified account that ticket proved. The claim resolves that permission again
//! before the text runs, and a result that speaks for a member never joins an operator's
//! turn.
use super::*;

/// The trusted identity a background submission speaks for: the member the policy
/// catalog admitted, and the verified account that proved it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Submitter {
    pub(super) member: String,
    pub(super) identity: auth::mercury::VerifiedIdentity,
}

impl AdmissionOrigin<'_> {
    /// The member a delegated submission speaks for, recorded with the receipt so the
    /// claim can recheck the permission it was admitted under.
    pub(super) fn submitter(&self) -> Option<Submitter> {
        match self {
            Self::Background { submitter, .. } => submitter.clone(),
            _ => None,
        }
    }
}

impl Receipt {
    /// Whether both receipts were started by the same claim, at one generation and
    /// owner epoch. A queued receipt has no generation, so it is never a member.
    pub(crate) fn same_execution(&self, other: &Receipt) -> bool {
        self.generation > 0 && self.generation == other.generation && self.owner_epoch == other.owner_epoch
    }
}
