use super::*;

impl Mercury {
    fn reload_machines(&mut self) -> Task<Message> {
        let Some(library) = &self.library else {
            self.machines = List::default();
            return Task::none();
        };
        let root = library.root();
        let mut owners = vec![Owner::local(root)];
        owners.extend(
            self.gateway_pool
                .values()
                .filter_map(|conn| Owner::remote(self, root, conn)),
        );
        owners[1..].sort_by(|a, b| (&a.label, &a.profile).cmp(&(&b.label, &b.profile)));
        // A new owner handle invalidates the previous request, even when
        // reloading the same socket or after replacing a login with the same id.
        self.machines.order.clear();
        self.machines.sections = owners
            .into_iter()
            .map(|owner| Section {
                owner: Arc::new(owner),
                rows: Vec::new(),
                loading: true,
                failed: false,
            })
            .collect();
        Task::batch(self.machines.sections.iter().map(|s| s.owner.load(self)))
    }

    pub(crate) fn machine_event(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Toggle if self.show_machine_chats() => {
                self.machines = List::default();
            }
            Event::Toggle => return self.reload_machines(),
            Event::Refresh if self.show_machine_chats() => return self.reload_machines(),
            Event::Retry(owner) => {
                let Some(section) = self
                    .machines
                    .sections
                    .iter_mut()
                    .find(|s| Arc::ptr_eq(&s.owner, &owner))
                else {
                    return Task::none();
                };
                let next = Arc::new((*owner).clone());
                section.owner = next.clone();
                section.failed = false;
                section.loading = true;
                return next.load(self);
            }
            Event::Loaded(owner, result) => {
                if !self.machines.contains(&owner) {
                    return Task::none();
                }
                let valid = owner.present(self)
                    && (owner.socket.is_none() || owner.connection(self).is_some());
                if let Some(section) = self
                    .machines
                    .sections
                    .iter_mut()
                    .find(|s| s.loading && Arc::ptr_eq(&s.owner, &owner))
                {
                    section.loading = false;
                    match result {
                        Ok(page) if valid => {
                            let page = Arc::unwrap_or_clone(page);
                            if section.owner.profile != page.profile {
                                Arc::make_mut(&mut section.owner).profile = page.profile;
                            }
                            section.rows = page.rows;
                        }
                        _ => {
                            section.rows.clear();
                            section.failed = true;
                        }
                    }
                    self.machines.index();
                }
            }
            Event::Search(query) => {
                self.machines.query = query;
                self.machines.page = 0;
            }
            Event::Page(page) => {
                if page < self.machines.filtered_rows(self).len().div_ceil(PAGE) {
                    self.machines.page = page;
                }
            }
            Event::Open(owner, id) => {
                if let Some(row) = self.machine_row(&owner, &id).cloned() {
                    if let Err(err) = self.open_machine_row(&owner, row) {
                        self.error(err);
                    }
                }
            }
            Event::Stop(owner, id, generation) => {
                // Interrupt only the subscribed execution that displayed this
                // button. A queued click may outlive a gateway or turn switch.
                if self.machine_row(&owner, &id).is_some_and(|row| {
                    self.current.as_ref().is_some_and(|current| {
                        current.id == id && row.directory == current.directory
                    })
                }) && owner.selected(self)
                    && generation == self.chat.generation
                    && (owner.socket.is_none() || owner.connection(self).is_some())
                {
                    return self.interrupt_gateway();
                }
            }
            Event::Refresh => {}
        }
        Task::none()
    }

    pub(super) fn machine_row(&self, owner: &Arc<Owner>, id: &str) -> Option<&SessionSummary> {
        self.machines
            .sections
            .iter()
            .find(|section| Arc::ptr_eq(&section.owner, owner))?
            .rows
            .iter()
            .find(|row| row.id == id)
    }

    fn open_machine_row(
        &mut self,
        owner: &Owner,
        mut summary: SessionSummary,
    ) -> Result<(), String> {
        if self.running || self.chat.submitting || self.draft_files.pending > 0 {
            return Err(
                "Wait for the current turn and attachments before switching machines.".into(),
            );
        }
        const CHANGED: &str = "The chat owner changed. Refresh connected chats and try again.";
        if !owner.present(self) {
            return Err(CHANGED.into());
        }
        let route = if owner.socket.is_some() {
            owner.connection(self).ok_or(CHANGED)?.route.clone()
        } else {
            // Re-read local metadata in case another window moved or removed it.
            let live = self
                .library
                .as_ref()
                .ok_or(CHANGED)?
                .session(&summary.id)
                .map_err(|_| CHANGED)?;
            if live.archived
                || live.directory != summary.directory
                || live.bot.is_some()
                || live.roster_audience.is_some()
            {
                return Err(CHANGED.into());
            }
            summary = live;
            remote::Route::Local
        };
        self.save_draft()?;
        self.connections
            .choose_chat_owner(&owner.root, owner.saved_id.as_deref(), &route)?;
        if remote::Route::selected(&owner.root, &self.connections)? != route {
            return Err(CHANGED.into());
        }
        self.machines = List::default();
        self.search.clear();
        self.archive_filter = ArchiveFilter::Active;
        self.bots.roster = false;
        self.route_to_chat(Some(summary));
        Ok(())
    }
}
