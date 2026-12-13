//! `message.react`: set, replace, or clear one actor's emoji reaction on
//! one transcript row, persisted with the chat. Kept in its own module so
//! the verb does not entangle the stored-session verbs.
use super::*;

fn not_found(message: &str) -> RpcError {
    RpcError::new(4004, "not_found", message.to_owned())
}

/// The transcript row a reaction targets: `row_id` (the 1-based ordinal the
/// transcript emits: one prompt row per turn, then one row per entry) wins;
/// otherwise the newest row with `newest_role`.
fn reaction_target(
    history: &mercury_engine::History,
    row_id: Option<u64>,
    newest_role: Option<&str>,
) -> std::result::Result<u64, RpcError> {
    fn entry_role(entry: &mercury_engine::Entry) -> &'static str {
        match entry {
            mercury_engine::Entry::User { .. } => "user",
            mercury_engine::Entry::Assistant { .. } => "assistant",
            mercury_engine::Entry::Tool { .. } => "tool",
        }
    }
    if let Some(row_id) = row_id {
        let total = history.turns.iter().map(|turn| 1 + turn.entries.len()).sum::<usize>() as u64;
        if row_id > total {
            return Err(RpcError::invalid("row_id out of range"));
        }
        return Ok(row_id);
    }
    let role = newest_role.ok_or_else(|| RpcError::invalid("row_id or newest_role is required"))?;
    let mut ordinal = 0u64;
    let mut newest = None;
    for turn in &history.turns {
        ordinal += 1;
        if role == "user" {
            newest = Some(ordinal);
        }
        for entry in &turn.entries {
            ordinal += 1;
            if entry_role(entry) == role {
                newest = Some(ordinal);
            }
        }
    }
    newest.ok_or_else(|| RpcError::invalid(format!("no message with role {role}")))
}

/// The reaction slot identity for this peer within the author kind: agent
/// reactions keep the legacy slot, a human reaction slots by the acting
/// identity (peer-route actor, scoped grant actor, or member id), and the
/// owner's own client keeps the legacy slot older saves read as.
fn reaction_actor(peer: &Peer, author: mercury_engine::ReactionAuthor) -> Option<String> {
    if author == mercury_engine::ReactionAuthor::Agent {
        return None;
    }
    if let Some(route) = peer.peer_route() {
        return Some(route.identity.actor.clone());
    }
    if let Some(grant) = peer.grant() {
        return Some(grant.actor.clone());
    }
    peer.member.map(|member| member.member().to_string())
}

impl Shared {
    /// `message.react`: set, replace, or clear one actor's emoji reaction
    /// on one transcript row, persisted with the chat. `row_id` names the row
    /// directly (the transcript's 1-based ordinal); a not-yet-persisted live
    /// message is named by `newest_role` instead. `emoji` null clears, and
    /// the same emoji again retracts.
    pub(super) async fn session_react(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if params.as_object().is_none_or(|object| {
            object.keys().any(|key| !matches!(key.as_str(), "session_id" | "profile" | "row_id" | "newest_role" | "emoji" | "author"))
        }) {
            return Err(RpcError::invalid("message.react accepts only session_id, profile, row_id, newest_role, emoji, and author"));
        }
        let target = required_string(params, "session_id")?.to_owned();
        if target.trim().is_empty() {
            return Err(RpcError::invalid("session_id is required"));
        }
        let row_id = match params.get("row_id") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64().filter(|row_id| *row_id >= 1)
                .ok_or_else(|| RpcError::invalid("row_id must be a positive integer"))?),
        };
        let newest_role = match params.get("newest_role") {
            None | Some(Value::Null) => None,
            Some(value) => Some(match value.as_str() {
                Some(role @ ("user" | "assistant" | "tool")) => role.to_owned(),
                _ => return Err(RpcError::invalid("newest_role must be user, assistant, or tool")),
            }),
        };
        let emoji = match params.get("emoji") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let emoji = value.as_str()
                    .ok_or_else(|| RpcError::invalid("emoji must be a string or null"))?
                    .trim();
                if emoji.is_empty() || emoji.len() > 128 {
                    return Err(RpcError::invalid("emoji must be 1-128 bytes"));
                }
                if emoji.chars().any(char::is_control) {
                    return Err(RpcError::invalid("emoji must not contain control characters"));
                }
                Some(emoji.to_owned())
            }
        };
        let author = match params.get("author") {
            None | Some(Value::Null) => mercury_engine::ReactionAuthor::User,
            Some(Value::String(author)) if author == "user" => mercury_engine::ReactionAuthor::User,
            Some(Value::String(author)) if author == "agent" => mercury_engine::ReactionAuthor::Agent,
            Some(_) => return Err(RpcError::invalid("author must be user or agent")),
        };
        // A member reaction is their own; only the private profile client
        // (the owner's own socket, like the agent's tool path) may record
        // an agent-authored reaction.
        if author == mercury_engine::ReactionAuthor::Agent && peer.member.is_some() {
            return Err(crate::teams::denied());
        }
        let library = self.library.clone();
        let named = target.clone();
        // An exact id wins; an exact title resolves too, with a
        // non-archived chat preferred (the record `session.list` hides).
        let resolved = blocking(move || -> anyhow::Result<Option<String>> {
            if library.session(&named).is_ok() {
                return Ok(Some(named));
            }
            let titled = library.sessions(None)?
                .into_iter().filter(|summary| summary.title == named);
            let mut titled = titled;
            let pick = titled.clone().find(|summary| !summary.archived).or_else(|| titled.next());
            Ok(pick.map(|summary| summary.id))
        }).await?
            .ok_or_else(|| not_found("session not found"))?;
        let at = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        let actor = reaction_actor(peer, author);
        // A live session reacts in its in-memory history and persists through
        // its writer while both locks are held, so no new turn can commit a
        // stale history over the reaction in between. The engine lock comes
        // first (the turn path is engine -> view) and is only tried: a busy
        // engine fences instead of waiting. The committed history is handed
        // to the engine as well, because the next turn starts from the
        // engine's history and its commit would otherwise delete the
        // reaction row the writer just saved.
        if let Some(session) = self.sessions.lock().await.get(&resolved).cloned() {
            let mut engine = match session.engine.try_lock() {
                Ok(engine) => engine,
                Err(_) => {
                    let view = lock(&session.view);
                    return Err(RpcError::fenced(
                        "session_busy",
                        "Finish the turn before reacting",
                        &view,
                    ));
                }
            };
            let mut view = lock(&session.view);
            if view.running {
                return Err(RpcError::fenced(
                    "session_busy",
                    "Finish the turn before reacting",
                    &view,
                ));
            }
            let row_id = reaction_target(&view.history, row_id, newest_role.as_deref())?;
            let mut history = view.history.clone();
            let recorded = history.set_reaction(row_id, author, actor.as_deref(), emoji.as_deref(), at);
            session.writer.save(&history).map_err(RpcError::internal)?;
            view.history = history.clone();
            engine.accept_committed_history(history);
            drop(view);
            drop(engine);
            self.emit(&session, "session.info", self.info(&session));
            return Ok(json!({"row_id": row_id, "reactions": recorded}));
        }
        // Stored only: open the chat's own store (its file lock refuses a
        // chat another process holds), react, and save it back.
        let library = self.library.clone();
        let stored_id = resolved.clone();
        let (row_id, recorded) = tokio::task::spawn_blocking(move || -> std::result::Result<(u64, Vec<mercury_engine::Reaction>), RpcError> {
            let summary = library.session(&stored_id).map_err(RpcError::internal)?;
            let (store, mut history) = mercury_engine::ConversationWriter::open(&summary.directory).map_err(RpcError::internal)?;
            let row_id = reaction_target(&history, row_id, newest_role.as_deref())?;
            let recorded = history.set_reaction(row_id, author, actor.as_deref(), emoji.as_deref(), at);
            store.save(&history).map_err(RpcError::internal)?;
            Ok((row_id, recorded))
        }).await.map_err(|_| RpcError::internal("spawn_blocking failed"))??;
        Ok(json!({"row_id": row_id, "reactions": recorded}))
    }

}
