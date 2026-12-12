//! Recoverable handoff between the locked transcript, memory owner and project catalog.
use super::*;
use governed_memory::ProtectedRoute;
use mercury_library::memory_plugin::MoveReceipt;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct MovedSource {
    pub id: String,
    pub generation: u64,
    #[serde(default)]
    pub admitted_through: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<CaptureBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_protected: Option<ProtectedRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<auth::mercury::VerifiedLogin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<MoveReceipt>,
    pub head: [u8; 32],
    pub binding: Option<CaptureBinding>,
    pub protected: Option<ProtectedRoute>,
}

#[derive(Serialize, Deserialize)]
struct MoveIntent {
    id: String,
    session: String,
    revision: u64,
    from: Option<String>,
    to: Option<String>,
    binding: Option<CaptureBinding>,
    protected: Option<ProtectedRoute>,
    head: [u8; 32],
}

const INTENT: &str = "memory-move.json";
pub(super) fn pending(dir: &Path) -> Result<bool> {
    Ok(dir.join(INTENT).try_exists()?)
}

impl Shared {
    pub(super) fn move_closed_chat(
        &self,
        peer: &Peer,
        summary: &SessionSummary,
        moved: &SessionSummary,
        workspace: Option<PathBuf>,
        selected: &profile_memory::Selected,
    ) -> Result<(SessionSummary, bool), RpcError> {
        let dir = &summary.directory;
        let (writer, history) = ConversationWriter::open(dir).map_err(|_| {
            RpcError::new(
                4001,
                "session_busy",
                "Close this conversation before moving it to another project",
            )
        })?;
        let mut saved = Settings::read_for_move(dir).map_err(RpcError::internal)?;
        let mut authority: Authority = writer
            .authority()
            .map(serde_json::from_value)
            .transpose()
            .map_err(RpcError::internal)?
            .unwrap_or_default();
        let path = dir.join(INTENT);
        let pending: Option<MoveIntent> = if pending(dir).map_err(RpcError::internal)? {
            Some(
                serde_json::from_reader(File::open(&path).map_err(RpcError::internal)?)
                    .map_err(RpcError::internal)?,
            )
        } else {
            None
        };
        let mut prior = summary.clone();
        if let Some(intent) = &pending {
            if intent.session != summary.id
                || intent.to != moved.project_id
                || (intent.from != summary.project_id && intent.to != summary.project_id)
                || (saved.metadata_revision != intent.revision
                    && saved.metadata_revision
                        != intent.revision.checked_add(1).ok_or_else(teams::denied)?)
            {
                return Err(RpcError::new(
                    4001,
                    "move_pending",
                    "Retry the original conversation move",
                ));
            }
            prior.project_id = intent.from.clone();
        }
        let scopes = if let Some(actor) = peer.member.as_ref() {
            let source = self.session_scope_for_policy(actor.profile(), &prior, true)?;
            let target = self.session_scope_for_policy(actor.profile(), moved, true)?;
            [
                (Some(source), &["rename_session"][..]),
                (Some(target), &["create_session", "view_session"][..]),
            ]
        } else {
            [(None, &[][..]), (None, &[][..])]
        };
        self.roster_publication(peer.member, &scopes, || Ok(()))?;
        if pending.is_none() && authority.unsettled_source() {
            if saved.governed_memory.is_none() && !peer.local_native {
                return Err(teams::denied());
            }
            self.stage_before_move(
                &prior,
                &history,
                &mut authority,
                &writer,
                selected,
                saved.governed_memory.is_some(),
            )
            .map_err(RpcError::internal)?;
        }
        let prior_binding = saved.memory_binding.clone();
        let prior_protected = saved.governed_memory.clone();
        let already_saved = pending
            .as_ref()
            .is_some_and(|p| Some(saved.metadata_revision) == p.revision.checked_add(1));
        if !already_saved {
            let mut binding = selected.binding(moved).map_err(RpcError::internal)?;
            if prior_protected.is_some() {
                let mut route = self
                    .protected_route(moved, None)
                    .map_err(RpcError::internal)?
                    .ok_or_else(teams::denied)?;
                route.source_identity = prior_protected
                    .as_ref()
                    .and_then(|r| r.source_identity.clone());
                saved.governed_memory = Some(route.clone());
                binding = prior_binding.clone().map(|mut b| {
                    b.project_id = moved.project_id.clone();
                    b.rel_id = route.owner.to_string();
                    b
                });
            }
            catalog::moved_settings(&mut saved, workspace, binding, dir)?;
        }
        if let Some(head) = authority.current_source_head() {
            let done = pending
                .as_ref()
                .is_some_and(|p| authority.source_moves.last().is_some_and(|m| m.id == p.id));
            if done {
                let accepted = authority.source_moves.last().ok_or_else(teams::denied)?;
                if !pending.as_ref().is_some_and(|p| {
                    p.binding == accepted.binding && p.protected == accepted.protected
                }) || accepted.binding != saved.memory_binding
                    || accepted.protected != saved.governed_memory
                    || accepted.head != head
                {
                    return Err(teams::denied());
                }
            } else {
                if already_saved {
                    return Err(teams::denied());
                }
                match (&prior_protected, &saved.governed_memory) {
                    #[cfg(feature = "reliquary")]
                    (Some(from), Some(to)) if from.profile == to.profile => {
                        use reliquary_governance::Permission;
                        let login = peer.verified_identity.as_ref().ok_or_else(teams::denied)?;
                        if from.owner != to.owner {
                            for permission in [
                                Permission::ReadArchive,
                                Permission::ReadEcho,
                                Permission::ReadMemory,
                                Permission::ExportOwner,
                                Permission::WithdrawSource,
                            ] {
                                self.check_protected(from, login, permission)
                                    .map_err(|_| teams::denied())?;
                            }
                            for permission in [
                                Permission::CaptureTurn,
                                Permission::ImportArchive,
                                Permission::ImportEcho,
                                Permission::CreateMemory,
                            ] {
                                self.check_protected(to, login, permission)
                                    .map_err(|_| teams::denied())?;
                            }
                        } else {
                            self.check_protected(from, login, Permission::ReadArchive)
                                .map_err(|_| teams::denied())?;
                        }
                    }
                    (None, None) if peer.local_native => {
                        let store = selected.native.as_ref().ok_or_else(teams::denied)?;
                        if pending.is_none() {
                            store
                                .check_move_source(
                                    prior_binding.as_ref().ok_or_else(teams::denied)?,
                                    saved.memory_binding.as_ref().ok_or_else(teams::denied)?,
                                    &summary.id,
                                )
                                .map_err(RpcError::internal)?;
                        }
                    }
                    _ => return Err(teams::denied()),
                }
                for row in &authority.receipts {
                    if let Some(capture) = &row.capture {
                        let turn = history
                            .turns
                            .get(capture.turn_index)
                            .ok_or_else(|| RpcError::internal("Captured turn is missing"))?;
                        if row.id != capture.admission_id
                            || row.generation != capture.generation
                            || capture.session_id != summary.id
                            || row.turn_index != Some(capture.turn_index)
                            || (!authority.moved_capture(row.generation)
                                && prior_protected.is_none()
                                && prior_binding.as_ref() != Some(&capture.binding))
                        {
                            return Err(RpcError::internal("Captured source binding differs"));
                        }
                        capture.verified_rows(turn).map_err(RpcError::internal)?;
                    }
                }
                let intent = if let Some(intent) = pending {
                    if intent.head != head
                        || intent.binding != saved.memory_binding
                        || intent.protected != saved.governed_memory
                    {
                        return Err(teams::denied());
                    }
                    intent
                } else {
                    let intent = MoveIntent {
                        id: new_id(),
                        session: summary.id.clone(),
                        revision: saved.metadata_revision - 1,
                        from: prior.project_id.clone(),
                        to: moved.project_id.clone(),
                        head,
                        binding: saved.memory_binding.clone(),
                        protected: saved.governed_memory.clone(),
                    };
                    let mut file = NamedTempFile::new_in(dir).map_err(RpcError::internal)?;
                    serde_json::to_writer(&mut file, &intent).map_err(RpcError::internal)?;
                    file.as_file().sync_all().map_err(RpcError::internal)?;
                    file.persist_noclobber(&path).map_err(RpcError::internal)?;
                    intent
                };
                let next = match (&prior_protected, &saved.governed_memory) {
                    #[cfg(feature = "reliquary")]
                    (Some(from), Some(to)) => {
                        let login = peer.verified_identity.as_ref().ok_or_else(teams::denied)?;
                        if from.profile != to.profile {
                            return Err(teams::denied());
                        }
                        if from.owner == to.owner {
                            MoveReceipt::unchanged(head)
                        } else {
                            let response = self
                                .operate_protected(
                                    from,
                                    login,
                                    mercury_reliquary_plugin::GovernedRelOperation::MoveSource {
                                        source_identity: from.source_identity(),
                                        destination: to.target(),
                                        conversation: summary.id.clone(),
                                        preceding_head: head,
                                        move_id: intent.id.clone(),
                                    },
                                )
                                .map_err(RpcError::internal)?;
                            if response["move_id"] != intent.id {
                                return Err(teams::denied());
                            }
                            serde_json::from_value::<MoveReceipt>(response)
                                .map_err(RpcError::internal)?
                        }
                    }
                    (None, None) if peer.local_native => {
                        let store = selected.native.as_ref().ok_or_else(teams::denied)?;
                        store
                            .move_source(
                                prior_binding.as_ref().ok_or_else(teams::denied)?,
                                saved.memory_binding.as_ref().ok_or_else(teams::denied)?,
                                &summary.id,
                                head,
                                &intent.id,
                            )
                            .map_err(RpcError::internal)?
                    }
                    _ => return Err(teams::denied()),
                };
                // A second cross-owner move carries on the outstanding destination
                // work. Independent re-extractions at older sources still run there.
                if next.resulting_head != head {
                    for row in &mut authority.source_moves {
                        if let Some(work) = &mut row.work {
                            work.destination_work = false;
                            if !work.source_work {
                                row.work = None;
                            }
                        }
                    }
                }
                authority.source_moves.push(MovedSource {
                    id: intent.id,
                    generation: authority
                        .receipts
                        .iter()
                        .filter_map(|r| r.capture.as_ref())
                        .filter(|r| r.receipt.is_none())
                        .map(|r| r.generation.saturating_sub(1))
                        .min()
                        .unwrap_or(authority.generation),
                    admitted_through: authority.generation,
                    head: next.resulting_head,
                    from: prior_binding.clone(),
                    from_protected: prior_protected.clone(),
                    actor: peer.verified_identity.clone(),
                    work: (next.source_work || next.destination_work).then_some(next),
                    binding: saved.memory_binding.clone(),
                    protected: saved.governed_memory.clone(),
                });
                authority
                    .persist(&writer, None)
                    .map_err(RpcError::internal)?;
            }
        } else if pending.is_some() {
            return Err(teams::denied());
        }
        self.roster_publication(peer.member, &scopes, || {
            // A failed prompt reset must leave the catalog at the source so a retry can finish.
            let refreshed = writer
                .clear_prompt_snapshots()
                .map_err(RpcError::internal)?;
            let result = self
                .library
                .move_session(&summary.id, moved.project_id.as_deref())
                .map_err(RpcError::internal)?;
            if let Err(error) = saved.save(dir) {
                if !path.exists() {
                    let _ = self
                        .library
                        .move_session(&summary.id, prior.project_id.as_deref());
                }
                return Err(RpcError::internal(error));
            }
            if path.try_exists().map_err(RpcError::internal)? {
                fs::remove_file(&path).map_err(RpcError::internal)?;
            }
            self.memory.wake.notify_one();
            Ok((result, refreshed))
        })
    }
}
