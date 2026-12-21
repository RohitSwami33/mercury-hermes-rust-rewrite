//! Scan durable queues on a worker before admitting recovered work on the gateway runtime.
use super::*;

impl Receipt {
    // A legacy Teams key identifies member work but cannot prove its grant.
    fn unverified_member_background(&self) -> bool {
        !self.internal_background && self.submitter.is_none() && self.member_turn.is_none()
            && matches!(&self.actor, Some(EffectActor::Producer { class }) if class == "delegated")
            && self.input_id.as_deref().is_some_and(|id| id.starts_with("teams:"))
    }

    fn restore_workspace(&mut self, dir: &Path, relocated_from: Option<&Path>) -> bool {
        let saved = self.workspace.as_deref().map(Path::new);
        // Before the marker existed, only the old path moved by session settings is evidence.
        let moved = relocated_from.is_some() && saved == relocated_from;
        if (self.session_workspace || moved) && !session_workspace(saved, dir) {
            self.workspace = Some(dir.join("workspace").to_string_lossy().into_owned());
            self.session_workspace = true;
            return true;
        }
        false
    }
}

impl View {
    /// A new submission can wait behind a failed claim, but cannot retry it.
    pub(super) fn can_claim_on_submit(&self, settings: &Settings) -> Result<bool, RpcError> {
        if let Some(head) = self.failed_queue_head() {
            if !head.matches_workspace(settings) {
                return Err(stale_workspace(self));
            }
            return Ok(false);
        }
        Ok(!self.running)
    }
}

impl Authority {
    // Group children have their own keys. Their original Teams key belongs to
    // the round root, which may already be terminal when recovery starts.
    pub(super) fn unverified_background(&self, receipt: &Receipt) -> bool {
        receipt.unverified_member_background() || receipt.group.as_ref().is_some_and(|member| {
            !member.first && self.round_receipts(&member.round).next().is_some_and(Receipt::unverified_member_background)
        })
    }

    pub(super) fn restore_queue_bindings(&mut self, dir: &Path, relocated_from: Option<&Path>) -> bool {
        let mut changed = false;
        for index in 0..self.receipts.len() {
            let receipt = &self.receipts[index];
            if !matches!(receipt.status.as_str(), "queued" | "parked") {
                continue;
            }
            if receipt.status == "queued" && self.unverified_background(receipt) {
                self.receipts[index].status = "parked".into();
                changed = true;
            }
            changed |= self.receipts[index].restore_workspace(dir, relocated_from);
        }
        changed
    }
}

impl Shared {
    pub(crate) async fn recover_queued(self: &Arc<Self>) -> Result<()> {
        for (id, inspection) in inspect_queues(self.library.clone(), self.hosted_rooms).await? {
            let result = match inspection {
                Ok(false) => continue,
                Ok(true) => match self.session(&id).await {
                    Ok(session) => self.start_next(session),
                    Err(error) => Err(anyhow::anyhow!(error.message)),
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                self.readiness.record_degradation(
                    "storage",
                    "session_recovery_failed",
                    "Review the saved sessions that could not be recovered.",
                );
                eprintln!("Skipped the queue of conversation {id}: {error:#}");
            }
        }
        Ok(())
    }
}

async fn inspect_queues(
    library: Library,
    hosted_rooms: bool,
) -> Result<Vec<(String, Result<bool>)>> {
    tokio::task::spawn_blocking(move || {
        Ok(library
            .authority_sessions()?
            .into_iter()
            .map(|summary| {
                let queued = needs_recovery(&summary.directory, hosted_rooms);
                (summary.id, queued)
            })
            .collect())
    })
    .await?
}

fn needs_recovery(directory: &Path, hosted_rooms: bool) -> Result<bool> {
    let settings = Settings::read(directory)?;
    if settings.channel_route.is_some() || settings.is_telegram_session() {
        return Ok(false);
    }
    let (_, authority) = mercury_engine::read_conversation(directory)?;
    let Some(authority) = authority
        .map(serde_json::from_value::<Authority>)
        .transpose()?
    else {
        return Ok(false);
    };
    let Some(head) = authority.next_receipt() else {
        return Ok(false);
    };
    if authority
        .route
        .check_hosted_execution(hosted_rooms)
        .is_err()
    {
        return Ok(true);
    }
    if head.status != "queued" {
        return Ok(false);
    }
    ensure!(
        authority.route.matches_receipt(head),
        "Queued admission belongs to an obsolete session route"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_contention_during_recovery_yields_the_gateway_thread() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.path().join("library.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let yielded = wait.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
            drop(lock);
            yielded
        });
        let (rows, _) = tokio::join!(biased; inspect_queues(library, false), async { let _ = release.send(()); });
        assert!(
            holder.join().unwrap(),
            "the scan blocked the only runtime thread"
        );
        assert!(rows.unwrap().is_empty());
    }
}

// Delegated background submissions. A member's answer arrives over a Teams ticket, so the
// receipt records the member and the verified account that ticket proved; the claim
// resolves that permission again before the text runs.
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
            let input_id = format!("teams:{}:{submission_id}", actor.member());
            if input_id.len() > 256 {
                return Err(RpcError::invalid("Invalid background submission"));
            }
            (input_id, Some(Submitter { member: actor.member().to_string(), identity }))
        } else {
            (submission_id.clone(), None)
        };
        let receipt = self
            .admit(session, text, Vec::new(), Some(input_id), true, &Default::default(), AdmissionOrigin::Background {
                unattended: false, scheduled_route: None, submitter, client: Some(peer),
            }, None)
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
        self.submit_background_attachments(session, text, Vec::new(), submission_id, unattended, scheduled_route, submitter).await
    }

    pub(crate) async fn submit_background_attachments(
        self: &Arc<Self>, session: Arc<LiveSession>, text: String, attachments: Vec<Attachment>,
        submission_id: String, unattended: bool, scheduled_route: Option<&provider_catalog::Selection>,
        submitter: Option<Submitter>,
    ) -> RpcResult {
        Attachment::validate_set(&attachments).map_err(|error| RpcError::invalid(error.to_string()))?;
        if (text.trim().is_empty() && attachments.is_empty()) || text.len() > MAX_PROMPT_BYTES || submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid("Invalid background submission"));
        }
        let origin = AdmissionOrigin::Background { unattended, scheduled_route, submitter, client: None };
        self.admit(session, text, attachments, Some(submission_id), true, &Default::default(), origin, None).await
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
    pub(super) fn settle_unadmitted_queue(
        writer: &ConversationWriter, view: &mut View, admits: &dyn Fn(&Receipt) -> bool,
    ) -> Result<()> {
        let mut next = view.authority.clone();
        if next.refuse_unadmitted_submitters(admits) {
            next.persist(writer, None)?;
            view.authority = next;
            view.revision += 1;
        }
        Ok(())
    }
}
