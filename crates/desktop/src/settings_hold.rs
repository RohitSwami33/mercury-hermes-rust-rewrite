//! Model and reasoning choices made while a reply is running.
//!
//! A gateway refuses to change a session's model or generation options mid-turn
//! (`session_busy`): the running turn keeps the settings it started with. The composer still
//! accepts a choice during a reply. A local chat applies the selected settings with its next
//! submission, so it only records that a change is waiting: a message queued behind the running
//! turn would be refused by the busy session. A remote chat's changes and a remote provider push
//! wait here, on the chat's own view, and are applied when that chat's turn ends. Switching chats
//! replaces the view, so a held change never reaches another chat.
use super::*;
use serde_json::{Map, Value};

#[derive(Default)]
pub(super) struct Held {
    changes: Map<String, Value>,
    provider: bool,
    pub(super) applying: bool,
    /// A local chat's model or options changed during the reply; the next submission applies them.
    pub(super) local: bool,
}

impl Held {
    pub(super) fn option(&self, key: &str) -> Option<&Value> { self.changes.get(key) }

    pub(super) fn blocks_queue(&self) -> bool { self.applying || !self.is_empty() }

    fn is_empty(&self) -> bool { self.changes.is_empty() && !self.provider && !self.local }
}

impl Mercury {
    /// Note a local chat's change made during a reply. Its next submission applies it.
    pub(super) fn hold_local_settings(&mut self) -> Task<Message> {
        self.chat.held.local = true;
        self.note(tr("Applies to your next message."));
        Task::none()
    }

    /// Keep a remote chat's settings change until its turn ends. Later picks of the same field win.
    pub(super) fn hold_remote_settings(&mut self, changes: Map<String, Value>) -> Task<Message> {
        self.chat.held.changes.extend(changes);
        self.note(tr("Applies when this reply finishes."));
        Task::none()
    }

    /// Keep a remote gateway's provider push until the running turn ends.
    pub(super) fn hold_provider_push(&mut self) {
        if !matches!(self.connections.config.mode, connections::Mode::Remote | connections::Mode::Ssh) {
            return;
        }
        self.chat.held.provider = true;
        self.note(tr("Model selected. It applies when this reply finishes."));
    }

    /// Apply what was held once the turn that was running has ended.
    pub(super) fn apply_held_settings(&mut self) -> Task<Message> {
        if self.running || self.chat.submitting || self.chat.held.applying {
            return Task::none();
        }
        let Held { changes, provider, .. } = std::mem::take(&mut self.chat.held);
        if !provider && changes.is_empty() { return Task::none(); }

        self.chat.held.applying = true;
        let epoch = self.run_id;
        let push = if provider {
            self.push_provider_to_remote().map(move |message| match message {
                Message::Models(models::Action::ProviderPushed(result)) => Message::Gateway(epoch, remote::Update::HeldProviderPushed(result)),
                message => message,
            })
        } else { Task::none() };
        let settings = if changes.is_empty() { Task::none() } else { self.sync_selected_settings(Some(changes)) };
        push.chain(settings).chain(Task::done(Message::Gateway(epoch, remote::Update::HeldSettingsApplied(provider))))
    }
}

#[cfg(test)]
mod tests;
