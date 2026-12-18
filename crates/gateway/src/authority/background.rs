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

impl Shared {
    pub(crate) async fn submit_background_rpc(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        reject_options(
            params,
            &[
                "api_text",
                "model_override",
                "turn_author",
                "voice_context",
                "voice_turn",
                "truncate_before_row_id",
                "truncate_before_user_ordinal",
                "truncate_before_message_id",
                "confirm_truncate",
                "display_kind",
            ],
        )?;
        let text = required_string(params, "text")?.trim().to_owned();
        let session = self.attached(params, peer).await?;
        if text.is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter a message or a staged attachment within the prompt limit",
            ));
        }
        let submission_id = optional_string(params, "submission_id")?
            .or(optional_string(params, "input_id")?)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("bg_{}", &new_id()[..6]));
        if submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid(
                "submission identity must contain 1-256 bytes",
            ));
        }
        let (input_id, submitter) = if let Some(actor) = peer.member {
            let summary = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &summary, &["use_session"])?;
            // The member is taken from the ticket that admitted this socket, never from
            // the submission ID the client sends, and the claim rechecks it.
            let identity = peer
                .verified_identity
                .as_ref()
                .ok_or_else(|| RpcError::new(4001, "untrusted_submitter", "A member submission needs a verified sign-in"))?
                .identity()
                .clone();
            (
                format!("teams:{}:{submission_id}", actor.member()),
                Some(Submitter { member: actor.member().to_string(), identity }),
            )
        } else {
            (submission_id.clone(), None)
        };
        let receipt = self
            .submit_background(session, text, input_id, false, None, submitter)
            .await?;
        let mut result = if peer.canonical {
            receipt
        } else {
            json!({"status":"streaming","admission_id":receipt["admission_id"]})
        };
        result["task_id"] = json!(submission_id);
        Ok(result)
    }

    pub(crate) async fn submit_background(self: &Arc<Self>, session: Arc<LiveSession>, text: String, submission_id: String, unattended: bool, scheduled_route: Option<&provider_catalog::Selection>, submitter: Option<Submitter>) -> RpcResult {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES || submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid("Invalid background submission"));
        }
        let origin = AdmissionOrigin::Background { unattended, scheduled_route, submitter };
        self.admit(session, text, Vec::new(), Some(submission_id), true, origin, None).await
    }

    /// Whether a submission's trusted submitter still holds this conversation.
    ///
    /// A receipt without a recorded submitter was admitted by this profile's own operator
    /// or producer and keeps its claim; a member's receipt is resolved again against the
    /// current policy, so a revoked member never runs their text.
    pub(super) fn submitter_admits(&self, summary: &SessionSummary, receipt: &Receipt) -> bool {
        let Some(submitter) = receipt.submitter.as_ref() else {
            return true;
        };
        let Some(actor) = self.auth.teams.admit(&submitter.identity.policy_binding()) else {
            return false;
        };
        actor.member().to_string() == submitter.member
            && self.authorize_member_session(&actor, summary, &["use_session"]).is_ok()
    }

    /// Settle queued background work whose submitter lost this conversation, so the
    /// queue advances to the next sender instead of running text for a lost actor.
    pub(super) fn settle_unadmitted_queue(&self, session: &LiveSession, view: &mut View) -> Result<()> {
        let summary = lock(&session.summary).clone();
        let mut next = view.authority.clone();
        if next.refuse_unadmitted_submitters(&|receipt| self.submitter_admits(&summary, receipt)) {
            next.persist(&session.writer, None)?;
            view.authority = next;
            view.revision += 1;
        }
        Ok(())
    }
}
