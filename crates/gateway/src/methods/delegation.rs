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
fn subagent_snapshot(row: &Progress) -> Value {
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
        "accepting_steer": false,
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
        let subagents: Vec<_> = rows.iter().filter(|row| is_live(&row.status)).map(subagent_snapshot).collect();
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
        if peer.member.is_some() || peer.grant().is_some() {
            let summary = lock(&session.summary).clone();
            if !self.caller_may_see(peer, &summary.id, &summary) {
                return Err(teams::denied());
            }
        }
        let cancelled = session
            .delegations
            .cancel(Some(&subagent_id))
            .map_err(RpcError::internal)?;
        Ok(json!({"found": cancelled > 0, "subagent_id": subagent_id}))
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
