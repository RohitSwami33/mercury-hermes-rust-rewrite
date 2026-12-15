//! The effective turn policy belongs to the attached session. The explicit
//! profile settings page has its own owner and never follows this selection.
use super::*;

#[derive(Default)]
pub(super) struct State {
    observed: Option<Observed>,
    pending: Option<Arc<Request>>,
}

struct Observed {
    profile: Option<String>,
    replay: Option<String>,
    value: Option<&'static str>,
    editable: bool,
}

impl Observed {
    fn read(info: &Value) -> Self {
        let field = |key: &str| {
            info[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Self {
            profile: field("profile_id"),
            replay: field("replay_epoch"),
            value: info["approval_mode"].as_str().and_then(known),
            editable: info["approval_mode_editable"] == true,
        }
    }
    fn same_owner(&self, other: &Self) -> bool {
        self.profile == other.profile && self.replay == other.replay
    }
}

fn known(raw: &str) -> Option<&'static str> {
    statusbar::APPROVAL_MODES
        .iter()
        .find(|m| m.0 == raw)
        .map(|m| m.0)
}

struct Request {
    connection: Arc<remote::Connection>,
    epoch: u64,
    sid: String,
    change: Option<&'static str>,
    notify: bool,
    cancel: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct Reply(Arc<Request>, Option<Value>);

impl State {
    fn cancel(&mut self) {
        if let Some(request) = self.pending.take() {
            request.cancel.cancel();
        }
    }

    pub(super) fn snapshot(&mut self, sid: Option<&str>, snapshot: &Value) {
        let info = &snapshot["info"];
        let stored = snapshot["stored_session_id"]
            .as_str()
            .or_else(|| info["stored_session_id"].as_str())
            .or_else(|| snapshot["session_id"].as_str());
        let next = Observed::read(info);
        if sid.is_none()
            || stored != sid
            || info["stored_session_id"]
                .as_str()
                .is_some_and(|id| Some(id) != sid)
        {
            *self = Self::default();
            return;
        }
        // Only a still-authorized write needs an acknowledgement and reread.
        // Archiving a chat can revoke edits without changing its identity.
        if !next.editable
            || next.value.is_none()
            || !self
                .pending
                .as_ref()
                .is_some_and(|r| r.change.is_some() && Some(r.sid.as_str()) == sid)
            || !self
                .observed
                .as_ref()
                .is_some_and(|old| old.same_owner(&next))
        {
            self.cancel();
        }
        self.observed = Some(next);
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Mercury {
    fn local_approval_draft(&self) -> bool {
        self.connections.config.mode == connections::Mode::Local
            && !self.chat.is_remote()
            && self.chat.sid.is_none()
            && !self.chat.creating
            && self.current.is_none()
            && self.library.is_some()
    }

    pub(crate) fn approval_mode(&self) -> &'static str {
        if self.local_approval_draft() {
            return known(&self.profile_settings.saved.approval_mode).unwrap_or("unknown");
        }
        if !self.chat.ready || !self.chat.connected() {
            return "unknown";
        }
        self.chat
            .approval
            .observed
            .as_ref()
            .and_then(|m| m.value)
            .unwrap_or("unknown")
    }

    pub(crate) fn approval_label(&self) -> &'static str {
        let mode = self.approval_mode();
        statusbar::APPROVAL_MODES
            .iter()
            .find(|m| m.0 == mode)
            .map_or(tr("Unknown"), |m| tr(m.1))
    }

    pub(crate) fn approval_highlighted(&self) -> bool {
        self.approval_mode() == "off" || self.statusbar.menu == Some(statusbar::Menu::Approval)
    }

    pub(crate) fn approval_unavailable(&self) -> Option<&'static str> {
        if self.chat.approval.pending.is_some() {
            return Some(tr("Waiting for the selected gateway."));
        }
        if self.approval_mode() == "unknown" {
            return Some(tr("Approval mode unavailable. Reconnect or reopen this chat."));
        }
        if self.running || self.chat.submitting || self.stopping {
            return Some(
                tr("This turn keeps its current policy. Wait until the turn ends to change it."),
            );
        }
        if self.local_approval_draft() {
            return None;
        }
        if !self
            .chat
            .approval
            .observed
            .as_ref()
            .is_some_and(|m| m.editable && m.profile.is_some() && m.replay.is_some())
            || self
                .chat
                .connection
                .as_ref()
                .is_none_or(|conn| conn.is_stock())
        {
            return Some(
                tr("This chat reports its policy but does not allow edits from this connection."),
            );
        }
        None
    }

    pub(crate) fn change_approval(&mut self, mode: &'static str) -> Task<Message> {
        if let Some(reason) = self.approval_unavailable() {
            self.error(reason);
            return Task::none();
        }
        if known(mode).is_none() {
            self.error(tr("Unknown approval mode."));
            return Task::none();
        }
        if self.local_approval_draft() {
            return profile_settings::update(self, profile_settings::Action::Approval(mode));
        }
        self.ask_approval_owner(Some(mode), true)
    }

    pub(crate) fn refresh_approval(&mut self, notify: bool) -> Task<Message> {
        if notify {
            self.note(crate::tr_format!("Approval mode: {}", "审批模式：{}", "核准模式：{}", self.approval_mode()));
        }
        if self.chat.approval.observed.is_none() {
            return Task::none();
        }
        self.ask_approval_owner(None, notify)
    }

    fn ask_approval_owner(&mut self, change: Option<&'static str>, notify: bool) -> Task<Message> {
        let (Some(connection), Some(sid)) = (self.chat.connection(), self.chat.sid.clone()) else {
            return Task::none();
        };
        if !self.chat.ready
            || !connection.is_open()
            || connection.is_stock()
            || self.chat.approval.pending.is_some()
        {
            return Task::none();
        }
        let request = Arc::new(Request {
            connection,
            epoch: self.run_id,
            sid,
            change,
            notify,
            cancel: CancellationToken::new(),
        });
        self.chat.approval.pending = Some(request.clone());
        Task::perform(
            async move {
                let response = request
                    .connection
                    .approval_request(&request.sid, change, &request.cancel)
                    .await;
                Reply(request, response)
            },
            Message::ApprovalResult,
        )
    }

    pub(crate) fn finish_approval(&mut self, reply: Reply) -> Task<Message> {
        let Reply(request, result) = reply;
        if !self
            .chat
            .approval
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, &request))
        {
            return Task::none();
        }
        self.chat.approval.pending = None;
        if request.epoch != self.run_id
            || !self.chat.ready
            || self.chat.sid.as_deref() != Some(&request.sid)
            || !request.connection.is_open()
            || !self
                .chat
                .connection
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &request.connection))
        {
            return Task::none();
        }
        if let Some(mode) = request.change {
            let confirmed = result
                .is_some_and(|value| value["key"] == "approval_mode" && value["value"] == mode);
            if !confirmed {
                self.error(
                    tr("The gateway did not confirm the approval change. Checking the current mode."),
                );
            } else if !self.chat.is_remote() {
                self.profile_settings.saved.approval_mode = mode.to_owned();
            }
            // A turn may have started since the edit. Read the effective
            // policy again before displaying the new value.
            return self.ask_approval_owner(None, confirmed);
        }
        let Some(current) = self.chat.approval.observed.as_mut() else {
            return Task::none();
        };
        let next = result
            .filter(|v| v["stored_session_id"] == request.sid)
            .map(|v| Observed::read(&v))
            .filter(|v| current.same_owner(v));
        if let Some(next) = next {
            *current = next;
        } else {
            current.value = None;
            current.editable = false;
        }
        if request.notify {
            self.note(crate::tr_format!("Approval mode: {}", "审批模式：{}", "核准模式：{}", self.approval_mode()));
        }
        Task::none()
    }
}
