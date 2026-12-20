//! Optional caller for a bot on another gateway. The owner supplies a dedicated
//! authenticated peer connection. This adapter never mints grants or changes routes.
use super::{ClientError, GatewayClient};
use crate::PeerIdentity;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Persist this record beside the original outgoing message before the first
/// delivery. It contains no message body, connection ticket or bearer token.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingBotTurn {
    profile_id: String,
    session_id: String,
    route_generation: u64,
    peer: PeerIdentity,
    request_id: String,
    deadline_ms: i64,
    fingerprint: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission_id: Option<String>,
}

impl PendingBotTurn {
    /// The deadline is the original sender's absolute Unix time in milliseconds.
    pub fn new(
        profile_id: &str,
        session_id: &str,
        route_generation: u64,
        peer: PeerIdentity,
        text: &str,
        deadline_ms: i64,
    ) -> Result<Self, ClientError> {
        if profile_id.is_empty()
            || session_id.is_empty()
            || route_generation == 0
            || text.trim().is_empty()
            || text.len() > mercury_engine::MAX_PROMPT_BYTES
        {
            return Err(ClientError::Transport(
                "invalid bot turn destination or message",
            ));
        }
        let mut turn = Self {
            profile_id: profile_id.into(),
            session_id: session_id.into(),
            route_generation,
            peer,
            request_id: uuid::Uuid::new_v4().simple().to_string(),
            deadline_ms,
            fingerprint: [0; 32],
            admission_id: None,
        };
        turn.fingerprint = turn.fingerprint(text);
        Ok(turn)
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    fn fingerprint(&self, text: &str) -> [u8; 32] {
        let bytes = serde_json::to_vec(&(
            &self.profile_id,
            &self.session_id,
            self.route_generation,
            &self.peer,
            &self.request_id,
            self.deadline_ms,
            text,
        ))
        .expect("strings and integers serialize");
        ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref()
            .try_into()
            .expect("SHA-256 digest")
    }

    /// Use the same record and message on a fresh connection after transport loss.
    /// A terminal, parked or unknown receipt is returned intact. Only queued and
    /// running work is polled. An uncertain effect is never submitted again.
    pub async fn deliver(
        &mut self,
        target: &mut GatewayClient,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, ClientError> {
        if self.fingerprint(text) != self.fingerprint {
            return Err(ClientError::Transport("the original bot turn changed"));
        }
        let remaining = self
            .deadline_ms
            .saturating_sub(chrono::Utc::now().timestamp_millis());
        if remaining <= 0 {
            return Err(ClientError::Timeout);
        }
        let budget = Duration::from_millis(remaining as u64);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ClientError::Cancelled),
            _ = tokio::time::sleep(budget) => Err(ClientError::Timeout),
            result = self.exchange(target, text) => result,
        }
    }

    async fn exchange(&mut self, target: &GatewayClient, text: &str) -> Result<Value, ClientError> {
        // Discovery and sends share the same exclusive connection borrow in deliver.
        // Even a resumed push must prove the target supports durable lookups.
        let info = target.request("runtime.describe", json!({})).await?;
        if info["profile_id"] != self.profile_id {
            return Err(ClientError::Transport(
                "bot turn belongs to a different profile",
            ));
        }
        let discovery = target.request("rpc.discover", json!({})).await?;
        if !discovery["methods"].as_array().is_some_and(|methods| {
            methods.iter().any(|method| method == "peer.result")
                && methods.iter().any(|method| method == "peer.submit")
        }) {
            return Err(ClientError::Transport(
                "bot target lacks peer receipt support",
            ));
        }
        let lookup = json!({
            "session_id":self.session_id, "route_generation":self.route_generation,
            "request_id":self.request_id,
        });
        let mut receipt = match target.request("peer.result", lookup.clone()).await {
            Ok(receipt) => receipt,
            Err(ClientError::Rpc {
                code: Some(4004),
                data,
                ..
            }) if data["reason"] == "not_found" && self.admission_id.is_none() => {
                let mut submission = lookup.clone();
                submission["peer"] = json!(self.peer);
                submission["text"] = json!(text);
                target.request("peer.submit", submission).await?
            }
            Err(error) => return Err(error),
        };
        let mut delay = Duration::from_millis(100);
        loop {
            self.verify(&receipt)?;
            match receipt["status"].as_str() {
                Some("terminal" | "unknown" | "parked") => return Ok(receipt),
                Some("queued" | "started") => {}
                _ => return Err(ClientError::Transport("unrecognized bot turn disposition")),
            }
            // No outbox or subsequent user message is needed to observe completion.
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(1));
            receipt = target.request("peer.result", lookup.clone()).await?;
        }
    }

    fn verify(&mut self, receipt: &Value) -> Result<(), ClientError> {
        let admission = receipt["admission_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(ClientError::Transport("bot receipt has no admission"))?;
        if receipt["ref"]["profile_id"] != self.profile_id
            || receipt["ref"]["session_id"] != self.session_id
            || receipt["route_generation"] != self.route_generation
            || receipt["request_id"] != self.request_id
            || receipt["peer"] != json!(self.peer)
            || self
                .admission_id
                .as_deref()
                .is_some_and(|id| id != admission)
        {
            return Err(ClientError::Transport(
                "bot receipt does not match the original request",
            ));
        }
        self.admission_id
            .get_or_insert_with(|| admission.to_owned());
        Ok(())
    }
}
