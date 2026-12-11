use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};

/// A server-issued, attenuated grant for existing sessions in one profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionGrant {
    pub actor: String,
    pub sessions: BTreeSet<String>,
    pub operations: BTreeSet<SessionOperation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOperation { Discover, Read, Submit, Control }

impl SessionGrant {
    /// Bound the grant and reject malformed identifiers before checking existence.
    pub(super) fn validate(&self) -> anyhow::Result<()> {
        fn valid(s: &str) -> bool {
            !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
        }
        anyhow::ensure!(valid(&self.actor) && !self.sessions.is_empty() && self.sessions.len() <= 256
            && self.sessions.iter().all(|id| valid(id)) && !self.operations.is_empty(), "invalid session grant");
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Principal {
    pub profile: String,
    pub actor: String,
    pub grant: Option<Arc<SessionGrant>>,
    pub peer_route: Option<Arc<crate::peer_routes::PeerRouteGrant>>,
    pub native_route_generation: Option<u64>,
}

impl Principal {
    pub fn full(profile: String, actor: String) -> Self { Self { profile, actor, grant: None, peer_route: None, native_route_generation: None } }
    pub fn scoped(profile: String, grant: SessionGrant) -> Self {
        Self::scoped_at_route(profile, grant, crate::peer_routes::initial_route_generation())
    }
    pub fn scoped_at_route(profile: String, grant: SessionGrant, generation: u64) -> Self {
        Self { profile, actor: grant.actor.clone(), grant: Some(Arc::new(grant)), peer_route: None, native_route_generation: Some(generation) }
    }
    pub fn peer(profile: String, route: crate::peer_routes::PeerRouteGrant) -> Self {
        let actor = route.identity.actor.clone();
        let grant = SessionGrant {
            actor: actor.clone(),
            sessions: BTreeSet::from([route.session_id.clone()]),
            operations: BTreeSet::from([SessionOperation::Discover, SessionOperation::Read, SessionOperation::Submit]),
        };
        Self { profile, actor, grant: Some(Arc::new(grant)), peer_route: Some(Arc::new(route)), native_route_generation: None }
    }
}

/// This allowlist is shared by dispatch and discovery. None means unavailable.
pub(crate) fn operation(method: &str) -> Option<SessionOperation> {
    use SessionOperation::*;
    Some(match method {
        "rpc.discover" | "runtime.describe" | "session.list" | "session.active_list" => Discover,
        "session.resume" | "session.activate" | "session.close" | "session.detach" | "session.account_usage" | "session.history" | "session.info" | "session.status" | "session.export" | "session.transcript" | "session.stats" |
        "session.events.since" | "session.events.stats" | "prompt.receipt" | "session.control.read" | "approval.pending" | "approval.received" | "rollback.session_diff" => Read,
        "prompt.submit" => Submit,
        "prompt.background" => Submit,
        "session.interrupt" | "prompt.cancel" | "prompt.replace_queued" | "prompt.steer_queued" | "session.steer" |
        "session.redirect" | "clarify.respond" | "session.control" | "session.cwd.set" | "approval.respond" | "prompt.resolve_unknown" |
        "prompt.resume_parked" => Control,
        _ => return None,
    })
}

pub(crate) fn handshake(method: &str) -> bool {
    matches!(method, "ping" | "gateway.ping" | "gateway.capabilities" | "client.capabilities")
}
