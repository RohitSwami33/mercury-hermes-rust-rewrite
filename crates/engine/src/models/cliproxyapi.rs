//! Host interface for the bundled CLIProxyAPI provider.
use super::Model;
use crate::{
    Config, ProviderKind,
    cliproxyapi::{Wire, root},
    provider::Provider,
};
use anyhow::{Context, Result, ensure};
use futures_util::future::BoxFuture;
use reqwest::Client;
use std::sync::OnceLock;

#[derive(Clone)]
pub struct ModelRoute {
    pub wire: Wire,
    pub max_output_tokens: Option<u64>,
    pub context_length: Option<u64>,
    pub reasoning_efforts: Vec<String>,
}

impl Default for ModelRoute {
    fn default() -> Self {
        Self {
            wire: Wire::ChatCompletions,
            max_output_tokens: None,
            context_length: None,
            reasoning_efforts: Vec::new(),
        }
    }
}

impl ModelRoute {
    pub(crate) fn clamp_effort<'a>(&'a self, selected: &'a str) -> &'a str {
        if selected == "none" {
            return selected;
        }
        let rank = |effort: &str| {
            [
                "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
            ]
            .iter()
            .position(|name| *name == effort)
            .unwrap_or_default()
        };
        let supported = self
            .reasoning_efforts
            .iter()
            .map(String::as_str)
            .filter(|value| *value != "none");
        if self.reasoning_efforts.is_empty() {
            return if selected == "ultra" { "max" } else { selected };
        }
        supported
            .clone()
            .take_while(|effort| rank(effort) <= rank(selected))
            .last()
            .or_else(|| supported.min_by_key(|effort| rank(effort)))
            .unwrap_or("none")
    }
}

/// Configuration projected by a stock provider without copying credentials into the saved-endpoint vault.
pub struct ConfiguredEndpoint {
    pub id: String,
    pub name: String,
    pub config: Config,
    pub preferred: bool,
    pub default_group: Option<String>,
}

/// Native provider discovery runs through the host's validated configuration and HTTP client.
pub trait ProviderCatalog: Send + Sync {
    fn cached(&self, config: &Config) -> Option<Vec<Model>>;
    fn discover<'a>(
        &self,
        config: &'a Config,
        client: &'a Client,
        refresh: bool,
    ) -> BoxFuture<'a, Result<Vec<Model>>>;
    fn route<'a>(
        &self,
        config: &'a Config,
        client: &'a Client,
        group: Option<&'a str>,
    ) -> BoxFuture<'a, ModelRoute>;
    fn context_length(&self, config: &Config) -> Option<u64>;
    fn identity(&self, config: &Config) -> Option<[u8; 32]>;
    fn group_label<'a>(&self, group: &'a str) -> &'a str;
    fn report<'a>(
        &self,
        config: &'a Config,
        client: &'a Client,
        group: Option<&'a str>,
        detail: bool,
        live: bool,
    ) -> BoxFuture<'a, Result<String>>;
    fn command<'a>(
        &self,
        root: &'a std::path::Path,
        config: Config,
        args: &'a str,
    ) -> BoxFuture<'a, Result<String>>;
    fn command_enabled(&self, _profile: &std::path::Path) -> bool {
        true
    }
    fn fallbacks(&self, _profile: &std::path::Path) -> crate::fallback::ImportedFallbacks {
        Default::default()
    }
    fn endpoints(&self, profile: &std::path::Path) -> Vec<ConfiguredEndpoint>;
    fn credential_variables(&self, profile: &std::path::Path) -> Vec<String>;
}

static CATALOG: OnceLock<&'static dyn ProviderCatalog> = OnceLock::new();

pub fn register_cliproxyapi(plugin: &'static dyn ProviderCatalog) {
    CATALOG.get_or_init(|| plugin);
}

fn installed() -> Result<&'static dyn ProviderCatalog> {
    CATALOG
        .get()
        .copied()
        .context("This Mercury build has no CLIProxyAPI provider plugin")
}

pub fn configured_cliproxyapi(profile: &std::path::Path) -> Vec<ConfiguredEndpoint> {
    // A bare relative store has an empty parent. Joining a filename to
    // that path would silently bind the reader to the working directory.
    if profile.as_os_str().is_empty() {
        return Vec::new();
    }
    CATALOG
        .get()
        .map_or_else(Vec::new, |provider| provider.endpoints(profile))
}

pub fn cliproxyapi_credential_variables(profile: &std::path::Path) -> Vec<String> {
    CATALOG
        .get()
        .map_or_else(Vec::new, |provider| provider.credential_variables(profile))
}

pub fn cliproxyapi_command_enabled(profile: &std::path::Path) -> bool {
    CATALOG.get().is_some_and(|provider| provider.command_enabled(profile))
}

pub(crate) fn cliproxyapi_fallbacks(profile: &std::path::Path) -> crate::fallback::ImportedFallbacks {
    CATALOG.get().map_or_else(Default::default, |provider| provider.fallbacks(profile))
}

pub fn catalog_storage_root() -> Result<std::path::PathBuf> {
    let standard = crate::history::Store::application_dir()?;
    let active = crate::Session::default_dir()?;
    Ok(if active.starts_with(&standard) {
        standard
    } else {
        active
    })
}

pub fn endpoint_key(config: &Config) -> Option<String> {
    (config.kind == ProviderKind::CliProxyApi)
        .then(|| root(&config.base_url).ok().map(|url| url.to_string()))
        .flatten()
}

pub(super) fn cached_catalog(config: &Config) -> Option<Vec<Model>> {
    CATALOG.get()?.cached(config)
}

pub(super) async fn discover(provider: &Provider, refresh: bool) -> Result<Vec<Model>> {
    installed()?
        .discover(provider.config(), provider.client(), refresh)
        .await
}

pub(crate) async fn resolve_route(provider: &Provider) -> Result<ModelRoute> {
    Ok(installed()?
        .route(
            provider.config(),
            provider.client(),
            provider.options().provider_group.as_deref(),
        )
        .await)
}

pub(crate) fn context_length(config: &Config) -> Option<u64> {
    CATALOG.get()?.context_length(config)
}

pub fn identity(config: &Config) -> Option<[u8; 32]> {
    CATALOG.get()?.identity(config)
}

pub fn group_label(group: &str) -> &str {
    CATALOG
        .get()
        .map_or(group, |provider| provider.group_label(group))
}

pub async fn command(root: &std::path::Path, config: Config, args: &str) -> Result<String> {
    let provider = installed()?;
    ensure!(provider.command_enabled(root), "The CLIProxyAPI status command is disabled for this profile");
    provider.command(root, config, args).await
}

fn management_base(config: &Config) -> &str {
    config.cliproxyapi.as_deref().and_then(|settings| settings.imported.as_ref())
        .and_then(|profile| profile.source_base.as_deref())
        .unwrap_or(&config.base_url)
}

pub fn management_root(config: &Config) -> Option<String> {
    (config.kind == ProviderKind::CliProxyApi)
        .then(|| root(management_base(config)).ok().map(|url| url.to_string()))
        .flatten()
}

pub async fn report(
    mut config: Config,
    group: Option<&str>,
    detail: bool,
    live: bool,
) -> Result<String> {
    ensure!(
        config.kind == ProviderKind::CliProxyApi,
        "Select a CLIProxyAPI endpoint"
    );
    if config.model.trim().is_empty() {
        config.model = "proxy-status".into();
    }
    config.base_url = management_base(&config).to_owned();
    let provider = Provider::for_catalog(config)?;
    installed()?
        .report(provider.config(), provider.client(), group, detail, live)
        .await
}
