//! Compression ancestry is shared by the whole-profile preview, picker and archive reader.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Origin {
    pub worker: bool,
    fork: bool,
    compressed: bool,
}

impl Origin {
    pub fn of(session: &UpstreamSession) -> Self {
        Self::read(
            session,
            session.raw.get("model_config").and_then(Value::as_str),
        )
    }

    pub fn read(session: &UpstreamSession, model_config: Option<&str>) -> Self {
        let config = model_config
            .and_then(|json| serde_json::from_str::<Value>(json).ok())
            .unwrap_or_default();
        let marked = |key: &str| !config[key].is_null();
        let delegated = marked("_delegate_from");
        let reset = marked("_reset_from");
        // A peer stamp can change source. Older workers only have the current
        // source or delegate marker. Adoption makes this a chat segment again.
        let worker = !marked("_chat_adopted")
            && !reset
            && (delegated
                || session.source == "subagent"
                || session.raw.get("created_source").and_then(Value::as_str) == Some("subagent"));
        Self {
            worker,
            fork: session.source == "tool" || marked("_branched_from") || delegated || reset,
            compressed: session.end_reason.as_deref() == Some("compression"),
        }
    }

    pub fn continues(self, parent: Self) -> bool {
        parent.compressed && !self.fork && (!self.worker || parent.worker)
    }
}

pub(super) fn preferred_child(a: &UpstreamSession, b: &UpstreamSession) -> std::cmp::Ordering {
    child_rank(a)
        .cmp(&child_rank(b))
        .then_with(|| b.last_activity_at.total_cmp(&a.last_activity_at))
        .then_with(|| b.started_at.total_cmp(&a.started_at))
        .then_with(|| b.id.cmp(&a.id))
}

pub(super) struct Lineage {
    pub sessions: Vec<UpstreamSession>,
    pub origins: HashMap<String, Origin>,
    pub continues: HashSet<String>,
}

impl Lineage {
    pub fn read(history: &UpstreamHistory) -> Result<Self> {
        let mut origins = HashMap::new();
        let sessions = history.session_metadata(Some(&mut origins))?;
        let continues = sessions
            .iter()
            .filter_map(|child| {
                let parent = origins.get(child.parent_session_id.as_ref()?)?;
                origins[&child.id]
                    .continues(*parent)
                    .then(|| child.id.clone())
            })
            .collect();
        Ok(Self {
            sessions,
            origins,
            continues,
        })
    }
}

impl UpstreamHistory {
    /// One searchable chain per conversation, newest activity first. The
    /// final segment is the picker target. Earlier IDs and titles remain searchable.
    pub fn conversations(&self) -> Result<Vec<Vec<UpstreamSession>>> {
        let Lineage {
            sessions,
            origins,
            continues,
        } = Lineage::read(self)?;
        let mut children = HashMap::<String, UpstreamSession>::new();
        let mut conversations = Vec::new();
        for session in sessions {
            if continues.contains(&session.id) {
                let parent = session
                    .parent_session_id
                    .clone()
                    .expect("continuation has a parent");
                if children
                    .get(&parent)
                    .is_none_or(|current| preferred_child(&session, current).is_lt())
                {
                    children.insert(parent, session);
                }
            } else if !origins[&session.id].worker && session.source != "tool" {
                conversations.push(vec![session]);
            }
        }
        for chat in &mut conversations {
            while let Some(child) = children.remove(&chat.last().unwrap().id) {
                ensure!(
                    chat.len() < 1000,
                    "Invalid or excessively deep upstream compression lineage"
                );
                chat.push(child);
            }
        }
        conversations.sort_by_cached_key(|chat| {
            let activity = chat.iter().map(|s| s.last_activity_at).fold(0.0, f64::max);
            std::cmp::Reverse((
                std::time::Duration::try_from_secs_f64(activity).unwrap_or_default(),
                chat[0].id.clone(),
            ))
        });
        Ok(conversations)
    }
}

pub(super) fn preserve_recency(record: &mut SessionRecord, archive: &UpstreamArchive) {
    let stamp = |seconds: f64| {
        let nanos = Duration::try_from_secs_f64(seconds).ok()?.as_nanos();
        let nanos = i64::try_from(nanos).ok().filter(|nanos| *nanos > 0)?;
        Some(
            chrono::DateTime::from_timestamp_nanos(nanos)
                .to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
    };
    if let Some(start) = stamp(archive.sessions[0].started_at) {
        record.created_at = start;
        let last = archive
            .sessions
            .iter()
            .map(|s| s.last_activity_at)
            .chain(archive.messages.iter().map(|m| m.timestamp))
            .fold(0.0, f64::max);
        record.last_active = stamp(last);
    }
}
