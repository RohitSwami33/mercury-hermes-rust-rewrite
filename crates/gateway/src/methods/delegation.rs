use super::*;
use mercury_engine::subagents::Progress;
use std::sync::atomic::Ordering;

/// Mercury statuses that count as live children. `cancelling` is live until
/// the child settles, but the published snapshot enum has no such value.
fn is_live(status: &str) -> bool {
    matches!(status, "queued" | "running" | "cancelling")
}

fn snapshot_status(status: &str) -> &str {
    if status == "cancelling" { "running" } else { status }
}

fn optional_text(value: &str) -> Value {
    if value.is_empty() { Value::Null } else { json!(value) }
}

/// The published `SubagentSnapshot` projection of one live ledger row.
fn subagent_snapshot(row: &Progress, accepting_steer: bool) -> Value {
    json!({
        "subagent_id": row.id,
        "parent_id": Value::Null,
        "depth": Value::Null,
        "goal": optional_text(&row.goal),
        "delegation_id": optional_text(&row.delegation_id),
        "model": optional_text(&row.model),
        "started_at": row.started_at,
        "status": snapshot_status(&row.status),
        "tool_count": row.tool_count,
        "last_tool": row.current_tool,
        "accepting_steer": accepting_steer,
        "child_session_id": Value::Null,
    })
}

/// The published `ActiveSubagent` projection used by `delegation.status`.
fn active_subagent(row: &Progress, owner_session_id: &str) -> Value {
    json!({
        "subagent_id": row.id,
        "parent_id": Value::Null,
        "depth": Value::Null,
        "goal": optional_text(&row.goal),
        "delegation_id": optional_text(&row.delegation_id),
        "model": optional_text(&row.model),
        "started_at": row.started_at,
        "status": snapshot_status(&row.status),
        "tool_count": row.tool_count,
        "owner_agent_session_id": owner_session_id,
    })
}

/// One recently finished-with-error ledger row as a `FailedDelegation`.
fn failed_delegation(row: &Progress) -> Value {
    json!({
        "delegation_id": row.delegation_id,
        "task_index": row.task_index,
        "status": row.status,
        "goal": row.goal,
        "error": row.summary,
        "dispatched_at": row.started_at,
        "completed_at": row.updated_at,
    })
}

impl Shared {
    /// Live sessions sorted by id, for deterministic roster/status order.
    async fn live_sessions(&self) -> Vec<(String, Arc<LiveSession>)> {
        let mut live: Vec<_> = self.sessions.lock().await.iter().map(|(id, s)| (id.clone(), s.clone())).collect();
        live.sort_by(|left, right| left.0.cmp(&right.0));
        live
    }

    fn caller_may_see(&self, peer: &Peer, id: &str, summary: &SessionSummary) -> bool {
        if let Some(actor) = peer.member {
            return self.member_views_session(&actor, summary);
        }
        if let Some(grant) = peer.grant() {
            return grant.sessions.contains(id);
        }
        true
    }

    /// `subagent.list`: live children from the caller's own attached session
    /// ledger only, plus its recently failed delegations. Another session's
    /// children never appear here.
    pub(super) async fn subagent_list(&self, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let session = self.attached(params, peer).await?;
        if peer.member.is_some() || peer.grant().is_some() {
            let summary = lock(&session.summary).clone();
            if !self.caller_may_see(peer, &summary.id, &summary) {
                return Err(teams::denied());
            }
        }
        let rows = session.delegations.list(None);
        let subagents: Vec<_> = rows
            .iter()
            .filter(|row| is_live(&row.status))
            .map(|row| subagent_snapshot(row, session.delegations.accepting_steer(&row.id)))
            .collect();
        let mut delegations: Vec<&Progress> = rows
            .iter()
            .filter(|row| matches!(row.status.as_str(), "failed" | "interrupted"))
            .collect();
        delegations.sort_by(|left, right| {
            (right.updated_at, right.started_at, &right.id).cmp(&(left.updated_at, left.started_at, &left.id))
        });
        let delegations: Vec<_> = delegations.into_iter().take(20).map(failed_delegation).collect();
        Ok(json!({"subagents": subagents, "delegations": delegations}))
    }

    /// `subagent.interrupt`: hard-interrupt one child owned by the caller's
    /// attached session. `found` is false when the id is foreign to this
    /// session or the child already finished.
    pub(super) async fn subagent_interrupt(&self, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let subagent_id = required_string(params, "subagent_id")?.trim();
        if subagent_id.is_empty() {
            return Err(RpcError::invalid("subagent_id required"));
        }
        let subagent_id = subagent_id.to_owned();
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary);
        if !self.caller_may_see(peer, &summary.id, &summary) {
            return Err(teams::denied());
        }
        let view = lock(&session.view);
        peer.check_native_route(&view)?;
        if view.authority.route.peer.is_some() {
            return Err(crate::authority::stale_route(&view));
        }
        let cancelled = self.member_session_publication(peer.member, &summary, &["view_session", "interrupt_turn"], || {
            session
                .delegations
                .cancel(Some(&subagent_id))
                .map_err(RpcError::internal)
        })?;
        Ok(json!({"found": cancelled > 0, "subagent_id": subagent_id}))
    }

    /// `subagent.steer`: deliver one steering message to a running child
    /// owned by the caller's attached session, through the child's live
    /// correction channel. Fails closed: an unknown or foreign subagent
    /// id is `not_found`, and a child that is not accepting a steer is
    /// refused. Nothing is ever broadcast to other children.
    pub(super) async fn subagent_steer(&self, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let subagent_id = required_string(params, "subagent_id")?.trim();
        if subagent_id.is_empty() {
            return Err(RpcError::invalid("subagent_id required"));
        }
        let subagent_id = subagent_id.to_owned();
        let text = required_string(params, "text")?;
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter a steering message within the prompt limit",
            ));
        }
        let text = text.to_owned();
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary);
        if !self.caller_may_see(peer, &summary.id, &summary) {
            return Err(teams::denied());
        }
        let view = lock(&session.view);
        peer.check_native_route(&view)?;
        if view.authority.route.peer.is_some() {
            return Err(crate::authority::stale_route(&view));
        }
        self.member_session_publication(peer.member, &summary, &["view_session", "steer_turn"], || {
            let known = session
                .delegations
                .list(Some(&subagent_id))
                .iter()
                .any(|row| row.id == subagent_id);
            if !known {
                return Err(RpcError::new(
                    4004,
                    "not_found",
                    "No such subagent in this session",
                ));
            }
            if !session.delegations.steer(&subagent_id, text) {
                return Err(RpcError::new(
                    4001,
                    "steer_unavailable",
                    "The subagent is not accepting a steer",
                ));
            }
            Ok(())
        })?;
        Ok(json!({"steered": true, "subagent_id": subagent_id}))
    }

    /// `subagent.tail`: the most recent bounded page of one owned child's
    /// stored transcript, paged backward with `before_cursor`. Fenced
    /// like `subagent.steer`: a child outside the caller's attached
    /// session ledger is `not_found`, never another session's rows. A
    /// child whose transcript is not stored yet tails as empty lines.
    pub(super) async fn subagent_tail(&self, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let subagent_id = required_string(params, "subagent_id")?.trim();
        if subagent_id.is_empty() {
            return Err(RpcError::invalid("subagent_id required"));
        }
        let subagent_id = subagent_id.to_owned();
        let limit = match params.get("limit") {
            None | Some(Value::Null) => 50usize,
            Some(value) => {
                let limit = value
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid("limit must be an integer"))?;
                usize::try_from(limit)
                    .ok()
                    .filter(|limit| (1..=200).contains(limit))
                    .ok_or_else(|| RpcError::invalid("limit must be between 1 and 200"))?
            }
        };
        let before_cursor = optional_string(params, "before_cursor")?;
        let session = self.attached(params, peer).await?;
        let session_id = lock(&session.summary).id.clone();
        if peer.member.is_some() || peer.grant().is_some() {
            let summary = lock(&session.summary).clone();
            if !self.caller_may_see(peer, &summary.id, &summary) {
                return Err(teams::denied());
            }
        }
        let row = session
            .delegations
            .list(Some(&subagent_id))
            .into_iter()
            .find(|row| row.id == subagent_id)
            .ok_or_else(|| RpcError::new(4004, "not_found", "No such subagent in this session"))?;
        let messages = if row.session_dir.as_os_str().is_empty() {
            Vec::new()
        } else {
            let record = read_record(&row.session_dir).map_err(RpcError::internal)?;
            transcript(&row.id, &record.history, record.authority.as_ref())
        };
        let scope = crate::transcript_page::Scope {
            profile: &self.profile_name,
            session: &row.id,
            view: crate::transcript_page::View::Display,
        };
        let window = crate::transcript_page::window(
            &messages,
            scope,
            crate::transcript_page::Request {
                latest: true,
                limit,
                offset: 0,
                before_cursor: before_cursor.as_deref(),
            },
        )
        .map_err(RpcError::invalid)?;
        let lines: Vec<Value> = messages[window.start..window.end].to_vec();
        Ok(json!({
            "subagent_id": row.id,
            "session_id": session_id,
            "status": row.status,
            "preview": row.preview,
            "summary": row.summary,
            "lines": lines,
            "count": window.end - window.start,
            "has_more": window.has_more,
            "next_cursor": window.next_cursor,
        }))
    }

    /// `subagent.roster`: per-conversation counts of live delegated children
    /// and running background processes across live sessions the caller may
    /// see. Needs no attached session.
    pub(super) async fn subagent_roster(&self, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let mut sessions = Vec::new();
        for (id, session) in self.live_sessions().await {
            let summary = lock(&session.summary).clone();
            if !self.caller_may_see(peer, &id, &summary) {
                continue;
            }
            let children = session
                .delegations
                .list(None)
                .iter()
                .filter(|row| is_live(&row.status))
                .count();
            let background = session
                .processes
                .list()
                .await
                .map_or(0, |rows| rows.iter().filter(|row| row["status"] == "running").count());
            if children == 0 && background == 0 {
                continue;
            }
            sessions.push(json!({"session_id": id, "subagents": children, "background": background}));
        }
        Ok(json!({"sessions": sessions}))
    }

    /// `delegation.status`: the running subagent tree across live sessions
    /// the caller may see, plus the spawn pause flag and the default
    /// delegation role's limits.
    pub(super) async fn delegation_status(&self, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let settings = ProfileSettings::load(self.library.root()).map_err(RpcError::internal)?;
        let delegation = &settings.delegation;
        let role = delegation
            .roles
            .get(&delegation.default_role)
            .cloned()
            .unwrap_or_default();
        let live = self.live_sessions().await;
        let paused = self.delegation_paused.load(Ordering::SeqCst)
            || live.iter().any(|(_, session)| session.delegations.is_paused());
        let mut active = Vec::new();
        for (id, session) in &live {
            let summary = lock(&session.summary).clone();
            if !self.caller_may_see(peer, id, &summary) {
                continue;
            }
            for row in session.delegations.list(None).iter().filter(|row| is_live(&row.status)) {
                active.push(active_subagent(row, id));
            }
        }
        active.sort_by(|left, right| {
            (left["started_at"].as_i64(), left["subagent_id"].as_str())
                .cmp(&(right["started_at"].as_i64(), right["subagent_id"].as_str()))
        });
        Ok(json!({
            "active": active,
            "paused": paused,
            "max_spawn_depth": role.max_depth,
            "max_concurrent_children": role.max_concurrent,
        }))
    }

    /// `delegation.pause`: block or unblock new spawns profile-wide. Children
    /// already running keep running. Defaults to paused when omitted.
    pub(super) async fn delegation_pause(&self, params: &Value, _peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let paused = match params.get("paused") {
            None | Some(Value::Null) => true,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| RpcError::invalid("paused must be a boolean"))?,
        };
        // Hold the session table lock across the flag store and the push
        // below, as one unit: a session opening concurrently seeds from
        // the flag under this same lock, so it can neither miss the push
        // nor seed from the stale value, and two concurrent pause calls
        // cannot interleave store-then-push into a diverged pair (flag
        // from one call, every live ledger from the other).
        let sessions = self.sessions.lock().await;
        self.delegation_paused.store(paused, Ordering::SeqCst);
        for session in sessions.values() {
            session.delegations.set_paused(paused);
        }
        Ok(json!({"paused": paused}))
    }
}
