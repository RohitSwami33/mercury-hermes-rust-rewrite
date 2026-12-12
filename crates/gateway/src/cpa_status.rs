//! Native command admission and profile scope for the CLIProxyAPI stock plugin.
use super::Shared;
use anyhow::Result;

pub(super) const DESCRIPTION: &str = "Show CLIProxyAPI account health or live quota";
pub(super) const USAGE: &str = "[quota] [endpoint] [provider]";
pub(super) const BUSY: &str = "The conversation still has work. Retry /cpa after it settles.";
pub(super) const UNAVAILABLE: &str = "CLIProxyAPI account status is unavailable for this profile.";

impl Shared {
    pub(super) fn cpa_command_enabled(&self) -> bool {
        mercury_engine::models::cliproxyapi_command_enabled(self.library.root())
    }

    pub(super) async fn cpa_report(&self, args: &str) -> Result<String> {
        anyhow::ensure!(self.cpa_command_enabled(), "{UNAVAILABLE}");
        mercury_engine::models::run_cliproxyapi_command(self.library.root(), self.profile_model().config, args).await
    }
}
