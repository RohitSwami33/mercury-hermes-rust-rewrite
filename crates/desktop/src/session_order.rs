//! The sidebar's session ordering (Mercury's sidebar filter menu): most recently active
//! first, newest created first, or by title. Pinned sessions keep their own manual order.
use crate::i18n::tr;
use mercury_library::SessionSummary;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum SessionOrder {
    #[default]
    Updated,
    Created,
    Title,
}

impl SessionOrder {
    pub(super) const ALL: [Self; 3] = [Self::Updated, Self::Created, Self::Title];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Updated => tr("Last active"),
            Self::Created => tr("Date created"),
            Self::Title => tr("Title"),
        }
    }

    pub(super) fn icon(self) -> &'static str {
        match self {
            Self::Updated => "clock",
            Self::Created => "add",
            Self::Title => "list-unordered",
        }
    }

    /// The timestamp the date dividers follow, when this ordering is by time.
    pub(super) fn time(self, summary: &SessionSummary) -> Option<&str> {
        match self {
            Self::Updated => Some(summary.recency()),
            Self::Created => Some(&summary.created_at),
            Self::Title => None,
        }
    }

    pub(super) fn sort(self, sessions: &mut [&SessionSummary]) {
        match self {
            // The library already lists sessions most recently active first.
            Self::Updated => {}
            Self::Created => sessions.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id))),
            Self::Title => sessions.sort_by_cached_key(|summary| (summary.title.to_lowercase(), summary.id.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SessionOrder;
    use mercury_library::SessionSummary;

    fn session(id: &str, title: &str, created: &str, active: &str) -> SessionSummary {
        serde_json::from_value(serde_json::json!({
            "id": id, "title": title, "project_id": null, "directory": "/tmp", "created_at": created,
            "updated_at": active, "last_active": active, "source": {"kind": "native"},
        }))
        .unwrap()
    }

    #[test]
    fn sessions_order_by_activity_creation_or_title() {
        let old = session("a", "zebra", "2026-11-01T00:00:00Z", "2026-12-03T00:00:00Z");
        let new = session("b", "Apple", "2026-12-01T00:00:00Z", "2026-12-02T00:00:00Z");
        let listed = [&old, &new];
        let order = |order: SessionOrder| {
            let mut sessions = listed.to_vec();
            order.sort(&mut sessions);
            sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>()
        };
        assert_eq!(order(SessionOrder::Updated), ["a", "b"]);
        assert_eq!(order(SessionOrder::Created), ["b", "a"]);
        assert_eq!(order(SessionOrder::Title), ["b", "a"]);
        assert_eq!(SessionOrder::Title.time(&old), None);
        assert_eq!(SessionOrder::Created.time(&old), Some("2026-11-01T00:00:00Z"));
    }
}
