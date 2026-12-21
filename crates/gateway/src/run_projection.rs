use super::{
    CancellationToken, LiveSession, MAX_PROMPT_BYTES, Peer, Principal, Receipt, RpcError,
    RpcResult, Shared, View, auth, live_tool_approvals, lock, new_id, project_event,
    required_string, turn_transcript,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

/// Only interactive channels and explicit API runs expose an answer path.
/// A scheduled or unattended turn must never wait for an absent client.
pub(super) fn can_clarify(receipt: &Receipt, session: &LiveSession) -> bool {
    if let Some(channel) = &receipt.channel {
        return channel.interactive;
    }
    if receipt.unattended
        || !matches!(receipt.actor, Some(super::EffectActor::Operator { .. }))
        || !receipt
            .input_id
            .as_deref()
            .is_some_and(|id| id.starts_with("api-run:"))
    {
        return false;
    }
    let settings = lock(&session.settings);
    settings.source == "api_server"
        && settings
            .creation_key
            .as_deref()
            .is_some_and(|key| key.starts_with("api-session:"))
}

impl Shared {
    pub(super) async fn http_run_snapshot(
        &self,
        session_id: &str,
        admission_id: &str,
        last_sequence: u64,
        replay_epoch: Option<&str>,
    ) -> RpcResult {
        let session = self.session(session_id).await?;
        let provider = self.provider();
        let mut protected: Vec<_> = provider.credential_values().collect();
        protected.push(&self.token);
        let view = lock(&session.view);
        let receipt = view
            .authority
            .receipts
            .iter()
            .find(|receipt| receipt.id == admission_id)
            .ok_or_else(|| {
                RpcError::new(4004, "not_found", "Run is unavailable in this session")
            })?;
        let mut snapshot = self.http_run_replay(&view, last_sequence, replay_epoch, admission_id);
        snapshot["receipt"] =
            receipt.value(&self.profile_id, session_id, self.authority_epoch, true);
        snapshot["messages"] = json!([]);
        snapshot["model"] = json!(receipt.model);
        if view.running && view.current_admission.as_deref() == Some(admission_id) {
            let now = chrono::Utc::now().timestamp_millis();
            let approvals =
                live_tool_approvals(&view.approvals).map(|(_, approval)| &approval.payload);
            let clarifications = view
                .clarifications
                .values()
                .filter(|prompt| prompt.expires_ms > now && !prompt.answer.is_closed())
                .map(|prompt| &prompt.payload);
            snapshot["open_requests"] = json!(approvals.chain(clarifications).collect::<Vec<_>>());
            if snapshot["snapshot_required"] == true
                && let Some(index) = receipt.turn_index
                && index < view.history.turns.len()
            {
                let retired: usize = view
                    .authority
                    .transcript_gaps()
                    .range(..=index)
                    .map(|(_, gap)| gap)
                    .sum();
                let preceding_rows: usize = view.history.turns[..index]
                    .iter()
                    .map(|turn| 1 + turn.entries.len())
                    .sum();
                snapshot["messages"] = Value::Array(
                    turn_transcript(
                        &view.history,
                        index,
                        admission_id,
                        Some(receipt),
                        None,
                        retired + preceding_rows,
                        0..1 + view.history.turns[index].entries.len(),
                    )
                    .map(|message| public_message(message, &protected))
                    .collect(),
                );
            }
        }
        Ok(snapshot)
    }

    fn http_run_replay(
        &self,
        view: &View,
        cursor: u64,
        replay_epoch: Option<&str>,
        admission_id: &str,
    ) -> Value {
        let truncated = view.replay_requires_snapshot(cursor, replay_epoch);
        let events: Vec<_> = if truncated {
            Vec::new()
        } else {
            view.replay_after(cursor)
                .filter(|event| run_event(event, admission_id))
                .map(|event| project_event(event, true))
                .collect()
        };
        // Keep the native session cursor even when some events belong to another run.
        json!({"count":events.len(),"events":events,"latest_seq":view.sequence,"last_sequence":view.sequence,
            "truncated":truncated,"snapshot_required":truncated,"epoch":self.epoch,"replay_epoch":view.replay_epoch,"open_requests":[]})
    }
}

fn run_event(event: &Value, admission_id: &str) -> bool {
    event["admission_id"] == admission_id
        && matches!(
            event["type"].as_str(),
            Some(
                "message.start"
                    | "message.delta"
                    | "message.interim"
                    | "message.correction"
                    | "message.complete"
                    | "message.warning"
                    | "tool.start"
                    | "tool.complete"
                    | "subagent.progress"
                    | "memory.recall"
                    | "approval.request"
                    | "approval.settled"
                    | "approval.cancelled"
                    | "clarify.request"
                    | "clarify.settled"
            )
        )
}

/// The request cannot set a principal, a local socket grant or the routed method.
pub(super) fn http_peer(shared: &Shared, access: &auth::Access) -> Peer {
    Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        principal: Some(Principal::full(shared.profile_id.clone(), "http".into())),
        allow_unattached: true,
        verified_identity: access.verified_identity().cloned(),
        member: access.member(),
        provider_admin: access.provider_admin(),
    }
}

#[derive(Clone)]
pub(super) struct Run {
    pub(super) session: String,
    pub(super) admission: String,
}

impl Run {
    pub(super) async fn snapshot(
        &self,
        shared: &Shared,
        sequence: u64,
        epoch: Option<&str>,
    ) -> RpcResult {
        shared
            .http_run_snapshot(&self.session, &self.admission, sequence, epoch)
            .await
    }

    pub(super) async fn cancel(&self, shared: &Arc<Shared>, access: &auth::Access) -> RpcResult {
        let session = shared.session(&self.session).await?;
        {
            let view = lock(&session.view);
            let receipt = view
                .authority
                .receipts
                .iter()
                .find(|r| r.id == self.admission)
                .ok_or_else(|| {
                    RpcError::new(4004, "not_found", "Run is unavailable in this session")
                })?;
            if receipt.actor.as_ref() != Some(&access.effect_actor()) {
                return Err(RpcError::new(
                    4403,
                    "permission_denied",
                    "Only the submitting operator may stop this run",
                ));
            }
        }
        // prompt.cancel rechecks the exact receipt while holding the turn lock.
        shared
            .dispatch(
                "prompt.cancel",
                &json!({"session_id":self.session,"admission_id":self.admission}),
                &http_peer(shared, access),
            )
            .await
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RunInput {
    input: String,
    pub(super) session_id: Option<String>,
    #[serde(default)]
    queued: bool,
}

fn unavailable() -> RpcError {
    RpcError::new(4004, "not_found", "This API run is unavailable")
}

fn session_prefix(access: &auth::Access) -> String {
    format!("api-session:{}:", access.run_scope())
}

pub(super) async fn session_for(
    shared: &Shared,
    access: &auth::Access,
    id: &str,
) -> Result<Arc<LiveSession>, RpcError> {
    let session = shared.session(id).await?;
    {
        let settings = lock(&session.settings);
        if settings.source != "api_server"
            || !settings
                .creation_key
                .as_deref()
                .is_some_and(|k| k.starts_with(&session_prefix(access)))
        {
            return Err(RpcError::new(
                4001,
                "foreign_session",
                "Choose a session created by this API credential, or open a new API session",
            ));
        }
    }
    Ok(session)
}

pub(super) fn metadata(session: &LiveSession) -> Value {
    let summary = lock(&session.summary);
    let view = lock(&session.view);
    json!({"id":summary.id,"session_id":summary.id,"title":summary.title,"source":"api_server",
        "created_at":summary.created_at,"updated_at":summary.updated_at,"running":view.running,
        "last_sequence":view.sequence,"replay_epoch":view.replay_epoch})
}

/// A normal session.create performs profile policy checks and persists a
/// keyed session. Always drop its transient subscription, even if the HTTP
/// client disconnected while the owner was publishing the session.
pub(super) async fn open_api_session(
    shared: &Arc<Shared>,
    access: &auth::Access,
    key: &str,
    title: Option<String>,
) -> Result<String, RpcError> {
    let peer = http_peer(shared, access);
    let params = json!({"source":"api_server","title":title,
        "request_id":format!("{}{key}",session_prefix(access))});
    let owner = shared.clone();
    tokio::spawn(async move {
        let snapshot = owner.dispatch("session.create", &params, &peer).await?;
        let id = required_string(&snapshot, "session_id")?.to_owned();
        if let Some(session) = owner.sessions.lock().await.get(&id) {
            peer.unsubscribe(session, &id);
        }
        Ok(id)
    })
    .await
    .map_err(RpcError::internal)?
}

impl Run {
    pub(super) fn id(&self, shared: &Shared) -> String {
        let tuple = json!([shared.profile_id, self.session, self.admission]);
        format!("run_{}", URL_SAFE_NO_PAD.encode(tuple.to_string()))
    }

    fn parse(shared: &Shared, id: &str) -> Result<Self, RpcError> {
        let bytes = id
            .strip_prefix("run_")
            .filter(|s| s.len() <= 1024)
            .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
            .ok_or_else(unavailable)?;
        let [profile, session, admission]: [String; 3] =
            serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        let run = Self { session, admission };
        if profile != shared.profile_id || run.id(shared) != id {
            return Err(unavailable());
        }
        Ok(run)
    }

    pub(super) async fn lookup(
        shared: &Shared,
        access: &auth::Access,
        id: &str,
    ) -> Result<Self, RpcError> {
        let run = Self::parse(shared, id)?;
        let session = session_for(shared, access, &run.session).await?;
        let view = lock(&session.view);
        let actor = access.effect_actor();
        if !view.authority.receipts.iter().any(|record| {
            record.id == run.admission
                && record.actor.as_ref() == Some(&actor)
                && record
                    .input_id
                    .as_deref()
                    .is_some_and(|input| input.starts_with("api-run:"))
        }) {
            return Err(unavailable());
        }
        Ok(run)
    }
}

pub(super) async fn admit(
    shared: &Arc<Shared>,
    access: &auth::Access,
    key: &str,
    input: RunInput,
) -> Result<(Run, bool), RpcError> {
    let id = match input.session_id {
        Some(id) => id,
        None => open_api_session(shared, access, key, None).await?,
    };
    let session = session_for(shared, access, &id).await?;
    let submission = format!("api-run:{key}");
    let replayed = shared.submission_receipt(&session, &submission).is_some();
    let receipt = shared
        .submit_http(
            &json!({"session_id":id,"submission_id":submission,
        "text":input.input,"queued":input.queued}),
            access.verified_identity().cloned(),
        )
        .await?;
    let admission = required_string(&receipt, "admission_id")?.to_owned();
    Ok((
        Run {
            session: id,
            admission,
        },
        replayed,
    ))
}

impl RunInput {
    pub(super) fn validate(&self) -> Result<(), RpcError> {
        if self.input.trim().is_empty() || self.input.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Provide a non-empty input within the prompt limit",
            ));
        }
        Ok(())
    }
}

pub(super) fn key_storage_error(_: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        4503,
        "storage_unavailable",
        "Cannot access the run request index. Retry with the same key.",
    )
}
pub(super) fn key_conflict() -> RpcError {
    RpcError::new(
        4001,
        "idempotency_key_conflict",
        "This Idempotency-Key is already bound to another request",
    )
}
pub(super) fn request_id() -> String {
    new_id()
}

pub(super) fn tool_update(shared: &Shared, kind: &str, event: &Value) -> Value {
    let provider = shared.provider();
    let mut protected: Vec<_> = provider.credential_values().collect();
    protected.push(&shared.token);
    tool_event(kind, event, &protected)
}

pub(super) fn tool_event(kind: &str, event: &Value, protected: &[&str]) -> Value {
    let payload = &event["payload"];
    let done = kind == "tool.completed";
    let content = if done {
        &payload["result"]
    } else {
        &payload["args"]
    };
    let raw = content
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| content.to_string());
    let preview = tool_preview(content, protected);
    let mut value = json!({"seq":event["seq"],"tool_id":payload["tool_id"],"tool":payload["name"],"preview":preview});
    if done {
        let parsed = serde_json::from_str::<Value>(&raw).ok();
        let result = parsed.as_ref().unwrap_or(content);
        value["error"] = json!(
            result["exit_code"].as_i64().is_some_and(|code| code != 0)
                || result
                    .get("error")
                    .is_some_and(|reason| !reason.is_null() && reason != false)
                || result["success"] == false
                || raw.trim_start().starts_with("BLOCKED:")
        );
    }
    value
}

fn tool_preview(content: &Value, protected: &[&str]) -> String {
    let raw = content.as_str().map(str::to_owned).unwrap_or_else(|| content.to_string());
    mercury_engine::memory_capture::redact_source_text(&raw, protected).chars().take(500).collect()
}

fn public_message(mut message: Value, protected: &[&str]) -> Value {
    if message["role"] == "tool" {
        for alias in ["text", "content"] {
            if let Some(content) = message.get_mut(alias) {
                *content = json!(tool_preview(content, protected));
            }
        }
    }
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for call in calls {
            if let Some(arguments) = call.get_mut("function").and_then(|function| function.get_mut("arguments")) {
                *arguments = json!(tool_preview(arguments, protected));
            }
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clarification, Config, Gateway, GatewayConfig, History};
    use mercury_engine::{Entry, Status, ToolCall, Turn};

    #[tokio::test]
    async fn gap_and_epoch_recovery_bound_tool_aliases_without_changing_history_or_pending_requests() {
        let home = tempfile::tempdir().unwrap();
        let credential = "fixture-provider-private-value";
        let gateway = Gateway::start(GatewayConfig::new(home.path(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: credential.into(), ..Default::default()
        })).await.unwrap();
        let shared = &gateway.shared;
        let chat = shared.library.create_session(None, Some("Replay")).unwrap();
        let session = shared.session(&chat.id).await.unwrap();
        let raw = format!("{credential} {} {}", shared.token, "界🙂".repeat(800));
        for (kind, field) in [("tool.started", "args"), ("tool.completed", "result")] {
            let mut event = json!({"seq":1,"payload":{"tool_id":"call-1","name":"fixture"}});
            event["payload"][field] = json!(raw);
            let projected = tool_update(shared, kind, &event);
            assert!(!projected.to_string().contains(credential));
            assert!(!projected.to_string().contains(&shared.token));
            assert!(projected["preview"].as_str().unwrap().chars().count() <= 500);
        }
        let entries = vec![
            Entry::Assistant { text: "ordinary assistant text".into(), continuation: None,
                calls: vec![ToolCall { id: "call-1".into(), name: "fixture".into(), arguments: raw.clone() }] },
            Entry::Tool { id: "call-1".into(), name: "fixture".into(), approved: true, result: raw.clone(), content: None },
        ];
        let receipt: Receipt = serde_json::from_value(json!({"id":"run-1","text":"question","attachments":[],
            "model":"fixture","options":{},"sequence":1,"generation":1,"status":"started","turn_index":0,"admitted_ns":1})).unwrap();
        let identity = receipt.effect_identity(&shared.profile_id, &chat.id);
        let pending = json!({"prompt_id":"pending-1","question":"Continue?","execution_generation":1});
        let (answer, _waiting) = async_channel::bounded(1);
        {
            let mut view = lock(&session.view);
            view.history = History::default();
            view.history.turns.push(Turn { prompt: "question".into(), context: String::new(), attachments: vec![],
                model: "fixture".into(), entries: entries.clone(), status: Status::Running, message_times: vec![] });
            view.authority.receipts.push_back(receipt);
            view.running = true;
            view.current_admission = Some("run-1".into());
            view.sequence = 30;
            view.evicted_through = 20;
            view.replay_epoch = "current-epoch".into();
            view.clarifications.insert("pending-1".into(), Clarification { identity, payload: pending.clone(), expires_ms: i64::MAX, answer });
        }
        for (cursor, epoch) in [(0, "current-epoch"), (30, "previous-epoch")] {
            let snapshot = shared.http_run_snapshot(&chat.id, "run-1", cursor, Some(epoch)).await.unwrap();
            assert_eq!(snapshot["snapshot_required"], true);
            assert_eq!(snapshot["open_requests"], json!([pending]));
            let messages = snapshot["messages"].as_array().unwrap();
            let assistant = messages.iter().find(|message| message["role"] == "assistant").unwrap();
            assert_eq!(assistant["text"], "ordinary assistant text");
            assert_eq!(assistant["content"], "ordinary assistant text");
            assert_eq!(assistant["tool_calls"][0]["id"], "call-1");
            assert!(assistant["tool_calls"][0]["function"]["arguments"].as_str().unwrap().chars().count() <= 500);
            let tool = messages.iter().find(|message| message["role"] == "tool").unwrap();
            assert_eq!(tool["tool_call_id"], "call-1");
            assert_eq!(tool["text"], tool["content"]);
            assert!(tool["text"].as_str().unwrap().chars().count() <= 500);
            let serialized = snapshot.to_string();
            assert!(!serialized.contains(credential));
            assert!(!serialized.contains(&shared.token));
        }
        {
            let mut view = lock(&session.view);
            assert_eq!(view.history.turns[0].entries, entries);
            view.running = false;
            view.current_admission = None;
            view.authority.receipts.clear();
            view.clarifications.clear();
        }
        drop(session);
        gateway.shutdown().await.unwrap();
    }
}
