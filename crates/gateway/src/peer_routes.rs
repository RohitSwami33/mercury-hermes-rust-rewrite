//! Transfer the producer route while the profile keeps its conversation writer.
use super::{Receipt, RpcError, RpcResult, Shared, View, lock, required_string};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_HANDOFFS: usize = 64;
const MAX_ROUTE_GENERATION: u64 = (1 << 53) - 1;
const MAX_ROOM_LEASE_SECONDS: u64 = 3_600;

pub mod peer_adapter {
    //! A bundled protocol adapter can serve existing peer routes, not create or transfer them.
    use super::{PeerIdentity, PeerRouteGrant, RpcError, Shared, lock};
    use axum::Router;
    use futures_util::future::BoxFuture;
    use serde_json::{Value, json};
    use std::{path::Path, sync::Arc};

    pub type Loader = fn(&Path, &str) -> anyhow::Result<Adapter>;
    pub type Forward = Box<dyn Fn(&Value) -> BoxFuture<'_, anyhow::Result<Value>> + Send + Sync>;

    #[derive(Default)]
    pub struct Adapter {
        pub routes: Router<PeerOwner>,
        pub forward: Option<Forward>,
    }

    #[derive(Clone)]
    pub struct PeerOwner(pub(crate) Arc<Shared>);

    pub struct Route<'a> {
        owner: &'a Arc<Shared>,
        grant: PeerRouteGrant,
    }

    /// Failures safe to project to a remote caller. Never forward an owner error string.
    #[derive(Debug)]
    pub enum Refusal {
        NotFound,
        Conflict,
        NotCancelable,
        Invalid,
        Unavailable,
    }

    impl From<RpcError> for Refusal {
        fn from(error: RpcError) -> Self {
            match error.data["reason"].as_str() {
                Some(
                    "not_found"
                    | "permission_denied"
                    | "stale_route"
                    | "room_lease_expired"
                    | "hosted_rooms_disabled",
                ) => Self::NotFound,
                Some("admission_conflict") => Self::Conflict,
                Some("invalid_params") => Self::Invalid,
                Some("admission_started" | "unknown_execution" | "admission_unknown") => {
                    Self::NotCancelable
                }
                _ => Self::Unavailable,
            }
        }
    }

    impl PeerOwner {
        /// Retrieve the identity from the owner's current grant, never from the request.
        pub async fn bind(
            &self,
            session: &str,
            generation: u64,
            hosted: bool,
        ) -> Result<Route<'_>, Refusal> {
            let grant = self.0.peer_route_grant(session, generation, hosted).await?;
            Ok(Route {
                owner: &self.0,
                grant,
            })
        }

        pub async fn stopped(&self) {
            self.0.shutdown.cancelled().await;
        }
    }

    impl Route<'_> {
        pub fn identity(&self) -> &PeerIdentity {
            &self.grant.identity
        }

        fn params(&self, request: &str) -> Value {
            json!({"session_id":self.grant.session_id, "route_generation":self.grant.generation, "request_id":request})
        }

        pub async fn send(&self, message_id: &str, text: &str) -> Result<Value, Refusal> {
            let mut params = self.params(message_id);
            params["peer"] = json!(self.grant.identity);
            params["text"] = json!(text);
            self.owner
                .submit_peer(&params, &self.grant)
                .await
                .map_err(Into::into)
        }

        // An external task id is the opaque admission id, not a peer-chosen message id.
        // Resolve it inside this grant only; native result/cancel recheck at the effect.
        pub async fn task(&self, id: &str, cancel: bool) -> Result<Value, Refusal> {
            let session = self.owner.session(&self.grant.session_id).await?;
            let params = {
                let view = lock(&session.view);
                let route = &view.authority.route;
                route.check_peer(&self.grant, self.owner.hosted_rooms)?;
                let peer = view
                    .authority
                    .receipts
                    .iter()
                    .find(|r| {
                        r.id == id
                            && route.matches_receipt(r)
                            && r.group.as_ref().is_none_or(|g| g.first)
                    })
                    .and_then(|r| r.peer_admission.as_ref())
                    .ok_or(Refusal::NotFound)?;
                self.params(&peer.request_id)
            };
            if cancel {
                Ok(self.owner.cancel_peer(&params, &self.grant).await?)
            } else {
                Ok(self.owner.peer_result(&params, &self.grant).await?)
            }
        }
    }
}

pub(super) fn initial_route_generation() -> u64 {
    1
}

pub(super) fn is_initial_route_generation(generation: &u64) -> bool {
    *generation == initial_route_generation()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerIdentity {
    pub agent: String,
    pub tenant: String,
    pub actor: String,
    pub context_id: String,
}

impl PeerIdentity {
    fn validate(&self) -> Result<()> {
        ensure!(
            valid_id(&self.agent)
                && valid_id(&self.actor)
                && valid_id(&self.context_id)
                && (self.tenant.is_empty() || valid_id(&self.tenant)),
            "Peer identity requires bounded agent, tenant, actor and context fields"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRoute {
    pub generation: u64,
    pub peer: Option<PeerIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted_room: Option<HostedRoomLease>,
}

/// The room lease and its route generation are stored in the conversation authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedRoomLease {
    pub expires_at_ms: i64,
}

impl Default for SessionRoute {
    fn default() -> Self {
        Self {
            generation: initial_route_generation(),
            peer: None,
            hosted_room: None,
        }
    }
}

impl SessionRoute {
    pub(super) fn is_native(&self) -> bool {
        self.peer.is_none() && self.hosted_room.is_none()
    }

    pub(super) fn require_unhosted_maintenance(&self) -> Result<(), RpcError> {
        if self.hosted_room.is_some() {
            return Err(RpcError::new(
                4001,
                "hosted_room_owned",
                "Return the room to native ownership before maintaining the conversation",
            ));
        }
        Ok(())
    }

    pub(super) fn matches_receipt(&self, receipt: &Receipt) -> bool {
        self.generation == receipt.route_generation
            && self.peer.as_ref() == receipt.peer_admission.as_ref().map(|peer| &peer.identity)
    }

    pub(super) fn check_hosted_execution(&self, enabled: bool) -> Result<(), RpcError> {
        if let Some(lease) = &self.hosted_room {
            if !enabled {
                return Err(hosted_rooms_disabled());
            }
            if lease.expires_at_ms <= chrono::Utc::now().timestamp_millis() {
                return Err(room_lease_expired());
            }
        }
        Ok(())
    }

    pub(super) fn check_peer(&self, grant: &PeerRouteGrant, enabled: bool) -> Result<(), RpcError> {
        if self.generation != grant.generation
            || self.peer.as_ref() != Some(&grant.identity)
            || self.hosted_room.is_some() != grant.hosted_room
        {
            return Err(stale_route());
        }
        self.check_hosted_execution(enabled)
    }
}

#[derive(Clone)]
pub(crate) struct PeerRouteGrant {
    pub session_id: String,
    pub generation: u64,
    pub identity: PeerIdentity,
    pub hosted_room: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PeerAdmission {
    pub identity: PeerIdentity,
    pub request_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct RouteHandoff {
    request_id: String,
    previous_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lease_seconds: Option<u64>,
    #[serde(flatten)]
    route: SessionRoute,
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}

pub(super) fn stale_route() -> RpcError {
    RpcError::new(
        4001,
        "stale_route",
        "This route generation no longer owns the session",
    )
}

fn room_lease_expired() -> RpcError {
    RpcError::new(4001, "room_lease_expired", "The hosted room lease expired")
}

fn hosted_rooms_disabled() -> RpcError {
    RpcError::new(
        4001,
        "hosted_rooms_disabled",
        "Hosted-room execution is disabled on this profile",
    )
}

#[derive(Debug)]
pub(super) struct BackgroundRouteChanged;

impl std::fmt::Display for BackgroundRouteChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The background producer no longer owns this session route")
    }
}

impl std::error::Error for BackgroundRouteChanged {}

#[derive(Debug)]
pub(super) struct HostedCommitExpired;

impl std::fmt::Display for HostedCommitExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The hosted room lease ended before the transcript committed")
    }
}

impl std::error::Error for HostedCommitExpired {}

pub(super) fn active_claim(view: &View, admission: &Receipt) -> Option<usize> {
    if !view.running || view.current_admission.as_deref() != Some(admission.id.as_str()) {
        return None;
    }
    view.authority.receipts.iter().position(|receipt| {
        receipt.id == admission.id
            && receipt.status == "started"
            && receipt.generation == admission.generation
            && receipt.route_generation == admission.route_generation
            && view.authority.route.matches_receipt(receipt)
    })
}

pub(super) fn peer_request_id(params: &Value) -> Result<&str, RpcError> {
    let request = required_string(params, "request_id")?;
    if !valid_id(request) {
        return Err(RpcError::invalid(
            "request_id must contain 1-256 bytes and no control characters",
        ));
    }
    Ok(request)
}

pub(super) fn check_peer_request(params: &Value, grant: &PeerRouteGrant) -> Result<(), RpcError> {
    if required_string(params, "session_id")? != grant.session_id {
        return Err(RpcError::new(
            4403,
            "permission_denied",
            "This peer grant serves a different session",
        ));
    }
    let generation = params["route_generation"]
        .as_u64()
        .ok_or_else(|| RpcError::invalid("route_generation is required"))?;
    if generation != grant.generation {
        return Err(stale_route());
    }
    Ok(())
}

impl Shared {
    pub(super) async fn session_route_rpc(&self, params: &Value) -> RpcResult {
        let session = self.resolve(params).await?;
        Ok(json!(lock(&session.view).authority.route))
    }

    pub(super) async fn peer_route_grant(
        &self,
        session_id: &str,
        expected_generation: u64,
        hosted_room: bool,
    ) -> Result<PeerRouteGrant, RpcError> {
        let session = self.session(session_id).await?;
        let view = lock(&session.view);
        let route = &view.authority.route;
        if route.generation != expected_generation || route.hosted_room.is_some() != hosted_room {
            return Err(stale_route());
        }
        route.check_hosted_execution(self.hosted_rooms)?;
        let identity = route.peer.clone().ok_or_else(stale_route)?;
        Ok(PeerRouteGrant {
            session_id: session_id.to_owned(),
            generation: route.generation,
            identity,
            hosted_room,
        })
    }

    pub(super) async fn handoff_route(&self, params: &Value) -> RpcResult {
        if params.get("lease_seconds").is_some() {
            return Err(RpcError::invalid("Use room.handoff for a hosted lease"));
        }
        self.transfer_route(params, None).await
    }

    pub(super) async fn handoff_hosted_room(&self, params: &Value) -> RpcResult {
        if !self.hosted_rooms {
            return Err(hosted_rooms_disabled());
        }
        let seconds = params["lease_seconds"]
            .as_u64()
            .filter(|value| (1..=MAX_ROOM_LEASE_SECONDS).contains(value))
            .ok_or_else(|| RpcError::invalid("lease_seconds must be an integer from 1 to 3600"))?;
        self.transfer_route(params, Some(seconds)).await
    }

    async fn transfer_route(&self, params: &Value, lease_seconds: Option<u64>) -> RpcResult {
        let request_id = peer_request_id(params)?;
        let previous_generation = params["expected_route_generation"]
            .as_u64()
            .ok_or_else(|| RpcError::invalid("expected_route_generation is required"))?;
        let target = params.get("peer").ok_or_else(|| {
            RpcError::invalid("Supply a peer identity or null for native ownership")
        })?;
        let peer: Option<PeerIdentity> = serde_json::from_value(target.clone())
            .map_err(|_| RpcError::invalid("Invalid peer identity"))?;
        if lease_seconds.is_some() && peer.is_none() {
            return Err(RpcError::invalid(
                "A hosted room lease requires a peer identity",
            ));
        }
        if let Some(identity) = &peer {
            identity
                .validate()
                .map_err(|error| RpcError::invalid(error.to_string()))?;
        }

        let session = self.resolve(params).await?;
        let _admissions = lock(&self.admissions);
        let summary = lock(&session.summary).clone();
        let settings = lock(&session.settings);
        let mut view = lock(&session.view);

        if let Some(prior) = view
            .authority
            .handoffs
            .iter()
            .find(|row| row.request_id == request_id)
        {
            if prior.previous_generation == previous_generation
                && prior.route.peer == peer
                && prior.lease_seconds == lease_seconds
            {
                return Ok(json!(prior));
            }
            return Err(RpcError::new(
                4001,
                "handoff_conflict",
                "The handoff request already names another transfer",
            ));
        }
        if view.authority.route.generation != previous_generation {
            return Err(stale_route());
        }
        if view.authority.route.hosted_room.is_some() && lease_seconds.is_none() && peer.is_some() {
            return Err(RpcError::invalid(
                "Use room.handoff to transfer a hosted room to another peer",
            ));
        }
        self.require_admission()?;
        if summary.archived
            || settings.channel_route.is_some()
            || settings.is_telegram_session()
            || matches!(settings.source.as_str(), "scheduled" | "webhook")
            || summary
                .bot
                .as_deref()
                .is_some_and(|bot| bot.starts_with("group:"))
        {
            return Err(RpcError::new(
                4001,
                "route_managed_elsewhere",
                "This conversation is archived or belongs to another producer",
            ));
        }
        self.settle_unavailable_hosted_queue(&session, &mut view)
            .map_err(RpcError::internal)?;
        let unsettled: Vec<_> = view
            .authority
            .receipts
            .iter()
            .filter(|receipt| receipt.status != "terminal")
            .collect();
        if !unsettled.is_empty() {
            let unknown = unsettled.iter().any(|receipt| receipt.status == "unknown");
            let (reason, message) = if unknown {
                (
                    "unknown_execution",
                    "Resolve the unknown turn before transferring the session",
                )
            } else {
                (
                    "session_busy",
                    "Settle existing work before transferring the session",
                )
            };
            let mut error = RpcError::new(4001, reason, message);
            error.data["unsettled"] = json!(
                unsettled
                    .iter()
                    .map(|receipt| json!({"admission_id":receipt.id,"status":receipt.status}))
                    .collect::<Vec<_>>()
            );
            return Err(error);
        }
        if view.running
            || !view.approvals.is_empty()
            || !view.clarifications.is_empty()
            || session.processes.has_running_jobs()
            || session.delegations.has_running_jobs()
            || lock(&session.member_controls)
                .values()
                .any(|controls| controls.has_running_jobs())
        {
            return Err(RpcError::new(
                4001,
                "session_busy",
                "Settle existing work before transferring the session",
            ));
        }
        if view.authority.session_loop.as_ref().is_some_and(|state| {
            state.next_due_ms.is_some() || state.active.is_some()
        }) {
            return Err(RpcError::new(
                4001,
                "session_busy",
                "Pause or stop the session loop before transferring the session",
            ));
        }
        // Engine maintenance can write the conversation even while its turn lane is idle.
        let _engine = session.engine.try_lock().map_err(|_| {
            RpcError::new(
                4001,
                "session_busy",
                "Wait for session maintenance before transferring it",
            )
        })?;
        let generation = previous_generation
            .checked_add(1)
            .filter(|value| *value <= MAX_ROUTE_GENERATION)
            .ok_or_else(|| {
                RpcError::new(
                    4001,
                    "route_generation_exhausted",
                    "This session cannot advance its route generation",
                )
            })?;
        let hosted_room = lease_seconds.map(|seconds| HostedRoomLease {
            expires_at_ms: chrono::Utc::now().timestamp_millis() + (seconds as i64 * 1_000),
        });
        let receipt = RouteHandoff {
            request_id: request_id.to_owned(),
            previous_generation,
            lease_seconds,
            route: SessionRoute {
                generation,
                peer,
                hosted_room,
            },
        };
        let mut authority = view.authority.clone();
        authority.route = receipt.route.clone();
        authority.staged.clear();
        authority.handoffs.push_back(receipt.clone());
        if authority.handoffs.len() > MAX_HANDOFFS {
            authority.handoffs.pop_front();
        }
        authority
            .persist(&session.writer, None)
            .map_err(RpcError::internal)?;
        view.authority = authority;
        view.revision += 1;
        self.emit_locked(
            &session,
            &summary.id,
            &mut view,
            "session.route.changed",
            json!({"generation":generation}),
        );
        Ok(json!(receipt))
    }

    fn checked_peer_receipt<'a>(
        &self,
        view: &'a View,
        grant: &PeerRouteGrant,
        request_id: &str,
    ) -> Result<&'a Receipt, RpcError> {
        view.authority.route.check_peer(grant, self.hosted_rooms)?;
        let identity = PeerAdmission {
            identity: grant.identity.clone(),
            request_id: request_id.to_owned(),
        };
        let receipt = view.authority.peer_receipt(&identity).ok_or_else(|| {
            RpcError::new(4004, "not_found", "No peer admission retains that request")
        })?;
        if !view.authority.route.matches_receipt(receipt) {
            return Err(stale_route());
        }
        Ok(receipt)
    }

    pub(super) async fn peer_result(&self, params: &Value, grant: &PeerRouteGrant) -> RpcResult {
        check_peer_request(params, grant)?;
        let request_id = peer_request_id(params)?;
        let session = self.session(&grant.session_id).await?;
        let view = lock(&session.view);
        let receipt = self.checked_peer_receipt(&view, grant, request_id)?;
        Ok(receipt.peer_value(&self.profile_id, &grant.session_id, self.authority_epoch))
    }

    pub(super) async fn cancel_peer(
        self: &Arc<Self>,
        params: &Value,
        grant: &PeerRouteGrant,
    ) -> RpcResult {
        check_peer_request(params, grant)?;
        let request_id = peer_request_id(params)?;
        let session = self.session(&grant.session_id).await?;
        let mut view = lock(&session.view);
        let receipt = self.checked_peer_receipt(&view, grant, request_id)?;
        let value = |row: &Receipt| row.peer_value(&self.profile_id, &grant.session_id, self.authority_epoch);
        match receipt.status.as_str() {
            "terminal" => return Ok(value(receipt)),
            "unknown" => {
                return Err(RpcError::new(
                    4001,
                    "unknown_execution",
                    "Only the native owner can resolve an unknown turn",
                ));
            }
            "queued" | "parked" => {}
            "started" if active_claim(&view, receipt).is_some() && view.generation == receipt.generation => {
                // The worker alone can publish the terminal disposition. Do not park other tasks.
                let result = value(receipt);
                Self::stop_active_turn(&session, &mut view, false)?;
                return Ok(result);
            }
            _ => {
                return Err(RpcError::new(
                    4001,
                    "admission_started",
                    "The requested admission is not the active turn",
                ));
            }
        }

        let mut next = view.authority.clone();
        let pending = next.receipts.iter_mut().find(|row| row.id == receipt.id)
            .expect("cloned authority retains the peer admission");
        pending.status = "terminal".into();
        pending.outcome = Some("cancelled".into());
        let result = value(pending);
        // A hosted lease can expire while the writer waits for the database transaction.
        if grant.hosted_room {
            let authority = serde_json::to_value(&next).map_err(RpcError::internal)?;
            session.writer.commit_checked(None, &authority, || {
                ensure!(next.route.check_hosted_execution(self.hosted_rooms).is_ok(), HostedCommitExpired);
                Ok(())
            }).map_err(|error| {
                if error.is::<HostedCommitExpired>() {
                    room_lease_expired()
                } else {
                    RpcError::internal(error)
                }
            })?;
        } else {
            next.persist(&session.writer, None).map_err(RpcError::internal)?;
        }
        view.authority = next;
        view.revision += 1;
        drop(view);
        self.emit(&session, "session.info", self.info(&session));
        if let Err(error) = self.start_next(session.clone()) {
            self.emit(&session, "error", json!({"message":error.to_string()}));
        }
        Ok(result)
    }
}
