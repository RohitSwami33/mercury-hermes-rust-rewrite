//! `client.hello`: the canonical client's first frame after a resumed
//! handshake, answered in one `SessionResumedResult`.
//!
//! Mercury has no skin engine (`gateway.ready` and `runtime.describe`
//! always carry an empty skin), so `skin_etag` answers the schema
//! default empty string rather than a digest of a skin that does not
//! exist. No per-connection capability state is stored either (the
//! `Peer` shape has nowhere to put one, like `client.capabilities`,
//! whose params are judged but not retained), so `capabilities_result`
//! mirrors that verb's answer exactly and a `device` claim is shape-
//! judged only: Mercury offers no device bridge to apply it to.
//!
//! `open_requests` is omitted, not emptied. Mercury approvals and
//! clarifications travel as events with payloads, never as
//! server-to-client JSON-RPC requests, so no `OpenRequestEntry`
//! producer exists; claiming an empty union while approvals are
//! pending would be false. A reconnecting client still receives
//! clarifications and the pending approval through the
//! `session.resume` snapshot it takes for snapshot-required rows.
//!
//! Replay is bounded to this process (`rpc.discover` limitations), so
//! only sessions already live in the session table can offer a replay
//! window. A watermark for a session that is not live — or whose
//! profile, gateway epoch, or replay epoch does not match — answers
//! `snapshot_required` with no events, exactly as
//! `session.events.since` judges a stale cursor, and never opens a
//! session as a handshake side effect. Grant-scoped, peer-route, and
//! member peers only ever see rows for sessions they may view.
use super::{Peer, RpcError, RpcResult, Shared, lock, project_event, visible_replay_event};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const HELLO_KEYS: &[&str] = &[
    "capabilities",
    "replay_epoch",
    "watermarks",
    "session_epochs",
    "session_profiles",
];
const CAPABILITY_KEYS: &[&str] = &["server_requests", "desktop_local", "client", "device"];
const CLIENT_KEYS: &[&str] = &["name", "version", "kind"];
const MAX_HELLO_MAP: usize = 256;
const MAX_HELLO_FIELD_BYTES: usize = 256;
const MAX_HELLO_REPLAY_BYTES: usize = 4 * super::MAX_REPLAY_BYTES;

fn hello_watermarks(params: &Value) -> Result<BTreeMap<String, u64>, RpcError> {
    let mut watermarks = BTreeMap::new();
    match params.get("watermarks") {
        None | Some(Value::Null) => {}
        Some(Value::Object(fields)) if fields.len() <= MAX_HELLO_MAP => {
            for (session_id, cursor) in fields {
                if session_id.is_empty() || session_id.len() > MAX_HELLO_FIELD_BYTES {
                    return Err(RpcError::invalid("watermark session identifiers must contain 1–256 bytes"));
                }
                let cursor = cursor
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid("watermarks must map sessions to integer sequences"))?;
                watermarks.insert(session_id.clone(), cursor);
            }
        }
        _ => return Err(RpcError::invalid("watermarks must map sessions to integer sequences")),
    }
    Ok(watermarks)
}

fn hello_strings(params: &Value, field: &str) -> Result<BTreeMap<String, String>, RpcError> {
    let mut values = BTreeMap::new();
    match params.get(field) {
        None | Some(Value::Null) => {}
        Some(Value::Object(fields)) if fields.len() <= MAX_HELLO_MAP => {
            for (key, value) in fields {
                if key.is_empty() || key.len() > MAX_HELLO_FIELD_BYTES {
                    return Err(RpcError::invalid("hello session identifiers must contain 1–256 bytes"));
                }
                let value = value
                    .as_str()
                    .filter(|value| value.len() <= MAX_HELLO_FIELD_BYTES)
                    .ok_or_else(|| RpcError::invalid("hello session maps must map sessions to strings of up to 256 bytes"))?;
                values.insert(key.clone(), value.to_owned());
            }
        }
        _ => return Err(RpcError::invalid("hello session maps must map sessions to strings")),
    }
    Ok(values)
}

/// Judge the `capabilities` claim's shape without retaining it, as
/// `client.capabilities` does: known fields only, booleans typed, the
/// client identity an object of strings, and a device claim an object
/// or null (its fields have no Mercury consumer to judge them by).
fn hello_capabilities(params: &Value) -> Result<(), RpcError> {
    let invalid = || RpcError::invalid("capabilities fields have invalid types");
    match params.get("capabilities") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(fields)) => {
            if fields.keys().any(|key| !CAPABILITY_KEYS.contains(&key.as_str())) {
                return Err(invalid());
            }
            for flag in ["server_requests", "desktop_local"] {
                if let Some(value) = fields.get(flag)
                    && !value.is_boolean()
                {
                    return Err(invalid());
                }
            }
            if let Some(client) = fields.get("client")
                && !client.is_null()
            {
                let Some(client) = client.as_object() else {
                    return Err(invalid());
                };
                if client.keys().any(|key| !CLIENT_KEYS.contains(&key.as_str()))
                    || client.values().any(|value| !value.is_string())
                {
                    return Err(invalid());
                }
            }
            if let Some(device) = fields.get("device")
                && !device.is_null()
                && !device.is_object()
            {
                return Err(invalid());
            }
            Ok(())
        }
        _ => Err(invalid()),
    }
}

impl Shared {
    pub(super) async fn client_hello(
        self: &std::sync::Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        if object.keys().any(|key| !HELLO_KEYS.contains(&key.as_str())) {
            return Err(RpcError::invalid("Unknown client.hello parameter"));
        }
        hello_capabilities(params)?;
        let gateway_epoch = params
            .get("replay_epoch")
            .filter(|value| !value.is_null())
            .map(|value| {
                value
                    .as_str()
                    .filter(|epoch| epoch.len() <= MAX_HELLO_FIELD_BYTES)
                    .ok_or_else(|| RpcError::invalid("replay_epoch must be a string of up to 256 bytes"))
            })
            .transpose()?;
        let watermarks = hello_watermarks(params)?;
        let session_epochs = hello_strings(params, "session_epochs")?;
        let session_profiles = hello_strings(params, "session_profiles")?;
        let epoch_stale = gateway_epoch.is_some_and(|epoch| epoch != self.epoch);

        let mut rows = Vec::new();
        let mut bytes_left = MAX_HELLO_REPLAY_BYTES;
        for (session_id, cursor) in watermarks {
            if peer.grant().is_some_and(|grant| !grant.sessions.contains(&session_id)) {
                continue;
            }
            if peer
                .peer_route()
                .is_some_and(|route| route.session_id != session_id)
            {
                continue;
            }
            let profile_stale = session_profiles
                .get(&session_id)
                .is_some_and(|profile| profile != &self.profile_id && profile != &self.profile_name);
            let live = self.sessions.lock().await.get(&session_id).cloned();
            match live {
                Some(session) => {
                    let summary = lock(&session.summary).clone();
                    if peer
                        .member
                        .is_some_and(|actor| !self.member_views_session(&actor, &summary))
                    {
                        continue;
                    }
                    let can_view_requests = self.can_view_replay_approvals(peer, &summary);
                    let view = lock(&session.view);
                    let mut truncated = profile_stale
                        || epoch_stale
                        || view.replay_requires_snapshot(
                            cursor,
                            session_epochs.get(&session_id).map(String::as_str),
                        );
                    let mut events = Vec::new();
                    if !truncated {
                        let mut row_bytes = 0;
                        for event in view.replay_after(cursor) {
                            let event = project_event(
                                &visible_replay_event(event, can_view_requests),
                                peer.scoped(),
                            );
                            row_bytes += event.to_string().len() + 1;
                            if row_bytes > bytes_left {
                                events.clear();
                                truncated = true;
                                break;
                            }
                            events.push(event);
                        }
                        if !truncated {
                            bytes_left -= row_bytes;
                        }
                    }
                    let count = events.len();
                    rows.push(json!({
                        "events": events,
                        "latest_seq": view.sequence,
                        "last_sequence": view.sequence,
                        "epoch": self.epoch,
                        "replay_epoch": view.replay_epoch,
                        "truncated": truncated,
                        "snapshot_required": truncated,
                        "count": count,
                        "session_id": session_id,
                        "error": Value::Null,
                    }));
                }
                None => {
                    if let Some(actor) = peer.member
                        && !self
                            .library
                            .session(&session_id)
                            .is_ok_and(|summary| self.member_views_session(&actor, &summary))
                    {
                        continue;
                    }
                    rows.push(json!({
                        "events": [],
                        "latest_seq": 0,
                        "last_sequence": 0,
                        "epoch": self.epoch,
                        "replay_epoch": session_epochs
                            .get(&session_id)
                            .cloned()
                            .unwrap_or_else(|| gateway_epoch.unwrap_or("").to_owned()),
                        "truncated": true,
                        "snapshot_required": true,
                        "count": 0,
                        "session_id": session_id,
                        "error": Value::Null,
                    }));
                }
            }
        }
        Ok(json!({
            "capabilities_result": {
                "server_requests": [],
                "declines_not_shown": false,
                "canonical_clarify_batch": false,
            },
            "skin_etag": "",
            "per_session_replay": rows,
        }))
    }
}
