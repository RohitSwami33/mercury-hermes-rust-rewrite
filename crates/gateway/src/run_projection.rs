use super::{
    RpcError, RpcResult, Shared, View, live_tool_approvals, lock, project_event, turn_transcript,
};
use serde_json::{Value, json};

impl Shared {
    pub(super) async fn http_run_snapshot(
        &self,
        session_id: &str,
        admission_id: &str,
        last_sequence: u64,
        replay_epoch: Option<&str>,
    ) -> RpcResult {
        let session = self.session(session_id).await?;
        let view = lock(&session.view);
        let receipt = view
            .authority
            .receipts
            .iter()
            .find(|receipt| receipt.id == admission_id)
            .ok_or_else(|| {
                RpcError::new(4004, "not_found", "Run is unavailable in this session")
            })?;
        let mut snapshot =
            self.http_run_replay(&view, last_sequence, replay_epoch, admission_id);
        snapshot["receipt"] =
            receipt.value(&self.profile_id, session_id, self.authority_epoch, true);
        snapshot["messages"] = json!([]);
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
                let retired: usize = view.authority.transcript_gaps().range(..=index).map(|(_, gap)| gap).sum();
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
