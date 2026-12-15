use super::*;

/// Instructions for the `prompt.btw` one-shot: answer only the side
/// question from the snapshot, never continue the main task.
const BTW_INSTRUCTIONS: &str = "\
You are the same AI assistant that is currently working inside the conversation transcribed below. \
The user has asked a quick SIDE question while the main work continues.\n\
Rules:\n\
- Answer ONLY the side question. Do not continue, redo, or critique the main task.\n\
- Do NOT call any tools. Answer directly in text.\n\
- Use the transcript as your primary context; it is a snapshot and may not include the very latest activity.\n\
- If the transcript does not contain enough information to answer, say so plainly instead of guessing.\n\
- Be concise and direct.";

/// The side-question bundle cap, enforced on instruction, transcript and
/// question lengths before the input is formatted.
const BTW_MAX_INPUT: usize = 256 * 1024;
const BTW_MAX_RESPONSE: usize = 16 * 1024;

/// Plain-text snapshot of recent conversation for `prompt.btw`: the active
/// summary pinned first, then the newest turns that fit the remaining
/// budget, each message capped and tool calls summarized by name.
/// Attachments are not rendered: the snapshot is text-only, as the stock
/// fallback renderer is. Read-only over a cloned history; the live session
/// is untouched.
fn btw_snapshot(history: &mercury_engine::History) -> String {
    const PER_MESSAGE_CAP: usize = 2000;
    const BUDGET: usize = 24_000;
    let clip = |text: &str| -> String {
        if text.len() > PER_MESSAGE_CAP {
            format!("{} […]", &text[..text.floor_char_boundary(PER_MESSAGE_CAP)])
        } else {
            text.to_owned()
        }
    };
    // The summary is pinned: oldest turns drop before it ever does.
    let summary_line = history.active_summary().map(|summary| format!("SUMMARY: {}", clip(&summary.text)));
    let budget = BUDGET.saturating_sub(summary_line.as_ref().map_or(0, |line| line.len() + 1));
    let through = history.active_summary().map_or(0, |summary| summary.through);
    let mut lines: Vec<String> = Vec::new();
    for turn in &history.turns[through..] {
        lines.push(format!("USER: {}", clip(&turn.prompt)));
        for entry in &turn.entries {
            match entry {
                Entry::User { text } => lines.push(format!("USER: {}", clip(text))),
                Entry::Assistant { text, calls, .. } => {
                    if !calls.is_empty() {
                        let names: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
                        lines.push(format!("ASSISTANT [called tools: {}]", names.join(", ")));
                    }
                    if !text.trim().is_empty() {
                        lines.push(format!("ASSISTANT: {}", clip(text)));
                    }
                }
                Entry::Tool { result, .. } => lines.push(format!("TOOL RESULT: {}", clip(result))),
            }
        }
    }
    let mut kept: Vec<&String> = Vec::new();
    let mut used = 0usize;
    for line in lines.iter().rev() {
        if used + line.len() + 1 > budget && !kept.is_empty() {
            break;
        }
        used += line.len() + 1;
        kept.push(line);
    }
    let omitted = kept.len() < lines.len();
    kept.reverse();
    let mut parts: Vec<String> = Vec::new();
    if let Some(summary) = summary_line {
        parts.push(summary);
    }
    if omitted {
        parts.push("[...older conversation omitted...]".to_owned());
    }
    parts.extend(kept.iter().map(|line| line.to_string()));
    if parts.is_empty() {
        "(no prior conversation)".to_owned()
    } else {
        parts.join("\n")
    }
}

/// Answer one side question on the detached task. Every failure is the
/// stock `error: ...` text, delivered as the event payload rather than an
/// RPC error: a blank (whitespace-only) question, an over-cap bundle, a
/// provider failure, and the stock 180-second bound all land the same way.
async fn btw_answer(
    shared: Arc<Shared>,
    config: Config,
    options: mercury_engine::models::GenerationOptions,
    transcript: &str,
    raw: &str,
) -> String {
    let question = raw.trim();
    if question.is_empty() {
        return "error: a side question is required".to_owned();
    }
    const OVERHEAD: usize = 128;
    if BTW_INSTRUCTIONS.len() + transcript.len() + question.len() + OVERHEAD > BTW_MAX_INPUT {
        return "error: prompt.btw input exceeds 256 KiB".to_owned();
    }
    let input = format!(
        "Conversation transcript (snapshot):\n-----\n{transcript}\n-----\n\nSide question: {question}"
    );
    let _foreground = shared.skill_foreground();
    let call = mercury_engine::oneshot_with_options(
        config, BTW_INSTRUCTIONS, &input, options, Some(BTW_MAX_RESPONSE),
    );
    match tokio::time::timeout(std::time::Duration::from_secs(180), call).await {
        Ok(Ok(text)) => text,
        Ok(Err(_)) => "error: the side-question provider failed".to_owned(),
        Err(_) => "error: side question timed out".to_owned(),
    }
}

impl Shared {
    /// `prompt.btw`: answer a side question over a read-only snapshot of the
    /// live conversation, without interrupting the running turn and without
    /// writing the exchange into session history. The stock contract is
    /// asynchronous: this RPC replies `{task_id}` at once, the side question
    /// runs detached on the session's own model route through the tool-free
    /// one-shot path, and the answer lands on the session's event stream as
    /// `btw.complete {task_id, question, text}` (failures as `error: ...`
    /// text, never an RPC error). The route is snapshotted with the config
    /// under one settings lock hold, mirroring `session.compress`: the
    /// session's provider group, native route (protocol and reasoning
    /// preserved through its generation options) and OpenCode session id
    /// travel with the call. An unknown session, a missing or non-string
    /// `text`, and an empty `text` are refused before the spawn; a
    /// whitespace-only question spawns and completes with the error text,
    /// as the stock empty-question check does.
    pub(super) async fn prompt_btw(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if !peer.canonical {
            return Err(RpcError::unsupported("Side questions require the native gateway protocol"));
        }
        if peer.grant().is_some_and(|grant| !grant.operations.contains(&crate::permissions::SessionOperation::Read)) {
            return Err(RpcError::new(4403, "permission_denied", "Side questions require permission to read this session"));
        }
        let session = self.attached(params, peer).await?;
        let raw = match optional_string(params, "text")? {
            Some(text) if text.len() > BTW_MAX_INPUT => {
                return Err(RpcError::invalid("text exceeds 256 KiB"));
            }
            Some(text) if !text.is_empty() => text.to_owned(),
            _ => return Err(RpcError::invalid("text is required")),
        };
        let admission = self.admit_operation()?;
        let actor = peer.member;
        let transcript = {
            let summary = lock(&session.summary);
            let view = lock(&session.view);
            peer.check_native_route(&view)?;
            if view.authority.route.peer.is_some() {
                return Err(RpcError::new(4001, "stale_route", "Side questions require the native route"));
            }
            self.member_session_publication(actor, &summary, &["view_session", "use_session"], || {
                Ok(btw_snapshot(&view.history))
            })?
        };
        let (config, mut options) = {
            let settings = lock(&session.settings);
            let config = lock(&session.config).clone();
            (config, settings.generation_options.clone())
        };
        if let Ok(engine) = session.engine.try_lock() {
            options.session_id = engine.opencode_session_id();
        }
        let task_id = format!("btw_{}", new_id());
        let event_task_id = task_id.clone();
        let shared = self.clone();
        let side_session = session.clone();
        self.gateway_tasks.spawn(async move {
            let _admission = admission;
            let text = btw_answer(shared.clone(), config, options, &transcript, &raw).await;
            let summary = lock(&side_session.summary);
            let mut view = lock(&side_session.view);
            let _ = shared.member_session_publication(actor, &summary, &["view_session", "use_session"], || {
                shared.emit_scoped_locked(
                    &side_session, &summary.id, &mut view, "btw.complete",
                    json!({"task_id": event_task_id, "question": raw, "text": text}),
                    EventScope::Session,
                );
                Ok(())
            });
        });
        Ok(json!({"task_id": task_id}))
    }
}
