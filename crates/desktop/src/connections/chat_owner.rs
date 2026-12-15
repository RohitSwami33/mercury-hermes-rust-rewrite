use super::*;
use crate::remote::Route;

impl State {
    /// Switch to a verified row's existing target. Do not adopt a saved row
    /// which was renamed to point elsewhere or another login on the same host.
    pub(crate) fn choose_chat_owner(
        &mut self,
        root: &Path,
        saved: Option<&str>,
        expected: &Route,
    ) -> Result<(), String> {
        if Route::selected(root, self)
            .as_ref()
            .is_ok_and(|current| current == expected)
        {
            return Ok(());
        }
        self.cancel_attempt();
        match expected {
            Route::Local => {
                let config = Config {
                    mode: Mode::Local,
                    url: String::new(),
                    ssh: Ssh::default(),
                    tls_ca: String::new(),
                    ..self.config.clone()
                };
                self.install_config(root, config)?;
                self.selected_mode = Mode::Local;
                self.draft_url.clear();
                self.draft_tls_ca.clear();
                self.draft_ssh = Ssh::default();
                self.manual_host = false;
                self.token.clear();
                self.has_token = false;
            }
            Route::Remote { .. } => {
                let id = saved.ok_or(tr("Reconnect this machine before opening the chat."))?;
                let row = self
                    .config
                    .registry
                    .get(id)
                    .ok_or(tr("This gateway has been removed."))?;
                let actual = Route::remote(root, &row.url, &row.tls_ca)?
                    .for_stock_profile(expected.profile().unwrap_or("default"))?;
                if &actual != expected {
                    return Err(tr("The gateway changed during selection.").into());
                }
                self.adopt(root, id)?;
                self.stock_profile = expected.profile().map(str::to_owned);
            }
        }
        self.provider = ProviderForm::default();
        self.dirty = false;
        Ok(())
    }
}
