//! `session.undo`: drop the last user turn (and everything after it) from
//! an idle session. The committed-rewind machinery owns the truncation,
//! its memory-source rollback, and the revision fencing; `removed` counts
//! transcript messages, as upstream counts history rows.
use super::*;

impl Shared {
    pub(super) async fn session_undo(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if let Some(intent) = params.get("intent").filter(|value| !value.is_null()) {
            if !matches!(intent.as_str(), Some("retry" | "undo")) {
                return Err(RpcError::invalid("intent must be retry or undo"));
            }
        }
        let session = self.attached(params, peer).await?;
        let sid = lock(&session.summary).id.clone();
        let (keep_turns, removed_before, revision, generation) = {
            let view = lock(&session.view);
            if view.running {
                return Err(RpcError::fenced(
                    "session_busy",
                    "Finish the turn before undoing it",
                    &view,
                ));
            }
            let keep = view.history.turns.iter().rposition(|turn| !turn.prompt.trim().is_empty()).unwrap_or(0);
            let before = transcript(&sid, &view.history, Some(&view.authority)).len();
            (keep, before, view.revision, view.generation)
        };
        let request_id = format!("undo:{}", Uuid::new_v4().simple());
        let inner = json!({
            "session_id": sid,
            "request_id": request_id,
            "payload": {"keep_turns": keep_turns},
            "expected_revision": revision,
            "expected_generation": generation,
        });
        self.rewind_committed(&session, &inner, peer).await?;
        let removed_after = {
            let view = lock(&session.view);
            transcript(&sid, &view.history, Some(&view.authority)).len()
        };
        Ok(json!({"removed": removed_before.saturating_sub(removed_after), "undo_hint": Value::Null}))
    }
}
