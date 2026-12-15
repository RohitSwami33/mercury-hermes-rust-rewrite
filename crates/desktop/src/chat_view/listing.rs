//! A search or archive filter can change many times during one active chat.
use super::*;
use std::{sync::Weak, time::Duration};

const SEARCH_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone)]
pub(crate) struct Request {
    owner: Weak<remote::Connection>,
    epoch: u64,
    revision: u64,
}

#[derive(Clone)]
pub(crate) enum Event {
    SearchReady(Request),
    Reply(Request, remote::Update),
}

impl Request {
    fn current(&self, app: &Mercury) -> bool {
        self.epoch == app.run_id
            && self.revision == app.chat.listing_revision
            && app
                .chat
                .connection
                .as_ref()
                .is_some_and(|active| self.owner.ptr_eq(&Arc::downgrade(active)))
    }
}

impl Mercury {
    pub(crate) fn toggle_chat_search(&mut self) -> Task<Message> {
        self.chat_search = !self.chat_search;
        if self.chat_search {
            return widget::operation::focus("mercury-session-search");
        }
        self.search_chats(String::new());
        Task::none()
    }

    pub(crate) fn search_chats(&mut self, value: String) {
        if value == self.search {
            return;
        }
        self.search = value;
        if self.connections.config.mode == connections::Mode::Local || self.search.is_empty() {
            self.refresh_sessions();
            return;
        }
        // Invalidate old replies as soon as the text changes, including during the delay.
        self.has_archived_sessions = false;
        if let Some(request) = self.next_listing() {
            self.chat.tasks.push(Task::perform(
                async { tokio::time::sleep(SEARCH_DELAY).await },
                move |()| Message::GatewayListing(Event::SearchReady(request.clone())),
            ));
        }
    }

    fn next_listing(&mut self) -> Option<Request> {
        self.chat.listing_revision = self.chat.listing_revision.wrapping_add(1);
        Some(Request {
            epoch: self.run_id,
            revision: self.chat.listing_revision,
            owner: Arc::downgrade(self.chat.connection.as_ref()?),
        })
    }

    pub(crate) fn update_listing(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::SearchReady(request) if request.current(self) => self.list_gateway_chats(),
            Event::Reply(request, update) if request.current(self) => {
                return self.gateway_update(update);
            }
            _ => {}
        }
        Task::none()
    }

    pub(crate) fn list_gateway_chats(&mut self) {
        let Some(request) = self.next_listing() else {
            return;
        };
        let Some(conn) = self.chat.connection.clone() else {
            return;
        };
        let archive = match self.archive_filter {
            ArchiveFilter::Active => "active",
            ArchiveFilter::Archived => "archived",
            ArchiveFilter::All => "all",
        };
        let query = json!({"scope":"stored","query":self.search,"archive":archive,"limit":1000});
        let mut tasks = Vec::with_capacity(2);
        if conn.is_stock() {
            if self.connections.stock_profiles.is_empty() {
                let profiles = conn.clone();
                tasks.push(Task::perform(
                    async move { profiles.stock_profiles().await },
                    remote::Update::StockProfiles,
                ));
            }
        } else if matches!(&conn.route, remote::Route::Remote { .. }) {
            let projects = conn.clone();
            tasks.push(Task::perform(
                async move { projects.request("projects.list", json!({})).await },
                remote::Update::Projects,
            ));
        }
        tasks.push(Task::perform(
            async move { conn.request("session.list", query).await },
            remote::Update::Listed,
        ));
        self.chat.tasks.push(
            Task::batch(tasks)
                .map(move |update| Message::GatewayListing(Event::Reply(request.clone(), update))),
        );
    }
}

#[cfg(test)]
mod tests;
