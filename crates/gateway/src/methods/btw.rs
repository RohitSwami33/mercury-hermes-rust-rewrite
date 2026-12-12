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

/// Plain-text snapshot of recent conversation for `prompt.btw`: newest-biased
/// fit to a fixed budget, each message capped, tool calls summarized by
/// name. Read-only over a cloned history; the live session is untouched.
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
    let mut lines: Vec<String> = Vec::new();
    let through = history.active_summary().map_or(0, |summary| summary.through);
    if let Some(summary) = history.active_summary() {
        lines.push(format!("SUMMARY: {}", clip(&summary.text)));
    }
    for turn in &history.turns[through..] {
        lines.push(format!("USER: {}", clip(&turn.prompt)));
        if !turn.context.trim().is_empty() {
            lines.push(format!("CONTEXT: {}", clip(&turn.context)));
        }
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
        if used + line.len() + 1 > BUDGET && !kept.is_empty() {
            break;
        }
        used += line.len() + 1;
        kept.push(line);
    }
    if kept.is_empty() {
        return "(no prior conversation)".to_owned();
    }
    let omitted = kept.len() < lines.len();
    kept.reverse();
    let body: Vec<&str> = kept.iter().map(|line| line.as_str()).collect();
    if omitted {
        format!("[...older conversation omitted...]\n{}", body.join("\n"))
    } else {
        body.join("\n")
    }
}

impl Shared {
    /// `prompt.btw`: answer a side question over a read-only snapshot of the
    /// live conversation, without interrupting the running turn and without
    /// writing the exchange into session history. The stock gateway spawns a
    /// detached side agent and delivers the answer later as a `btw.complete`
    /// event; Mercury answers synchronously on the session's own model route
    /// through the tool-free one-shot path (like `llm.oneshot`, but with the
    /// snapshot as context), so the RPC result carries the answer directly.
    /// Nothing here queues under, steers, or cancels the live turn: no
    /// transcript entry, receipt, or queue state is touched.
    pub(super) async fn prompt_btw(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let question = optional_string(params, "text")?.unwrap_or_default();
        let question = question.trim();
        if question.is_empty() {
            return Err(RpcError::invalid("text is required"));
        }
        let history = lock(&session.view).history.clone();
        let transcript = btw_snapshot(&history);
        let input = format!(
            "Conversation transcript (snapshot):\n-----\n{transcript}\n-----\n\nSide question: {question}"
        );
        if input.len() > 256 * 1024 {
            return Err(RpcError::invalid("prompt.btw input exceeds 256 KiB"));
        }
        let _foreground = self.skill_foreground();
        let config = lock(&session.config).clone();
        let group = lock(&session.settings).generation_options.provider_group.clone();
        let route = mercury_engine::inference::ProviderRoute::new(config, group)
            .with_native(self.provider_route());
        let (text, route) = mercury_engine::oneshot_on_route(route, BTW_INSTRUCTIONS, &input)
            .await
            .map_err(RpcError::internal)?;
        let sid = lock(&session.summary).id.clone();
        let mut result = json!({"session_id": sid, "question": question, "text": text});
        if peer.member.is_none() {
            result["route"] = serde_json::to_value(&route).map_err(RpcError::internal)?;
        }
        Ok(result)
    }
}
