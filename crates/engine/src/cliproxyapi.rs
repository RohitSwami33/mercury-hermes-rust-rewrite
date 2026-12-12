//! Settings for a CLIProxyAPI catalog and its optional inference gateway.
use anyhow::{Result, anyhow, ensure};
use reqwest::{
    ClientBuilder, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::HeaderValue,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use crate::provider::Protocol;

pub const SETTINGS_ENV: &str = "MERCURY_CLIPROXYAPI_SETTINGS";
const MAX_SETTINGS_BYTES: usize = 16 * 1024;

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CliproxyApiOptions {
    pub management_api_key: String,
    pub billing: Option<BillingGateway>,
    pub groups: BTreeMap<String, GroupOverride>,
    #[serde(skip)]
    pub imported: Option<ImportedProfile>,
    #[serde(skip)]
    pub management_binding: Option<[u8; 32]>,
    #[serde(skip)]
    pub metadata: BTreeMap<String, CatalogMetadataPreference>,
    #[serde(skip)]
    invalid_env: bool,
}

/// Profile-local declarations supplied by the stock provider. These stay outside the vault.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ImportedProfile {
    pub source_key_env: String,
    pub source_base: Option<String>,
    pub management_key_env: Option<String>,
    pub billing_key_env: Option<String>,
    pub group_key_envs: BTreeMap<String, String>,
    pub group_errors: BTreeMap<String, String>,
    pub selected: Option<ImportedSelection>,
    pub reasoning_effort: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ImportedSelection {
    pub model: Option<String>,
    pub group: Option<String>,
    pub wire: Option<Wire>,
    pub base_url: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct CatalogMetadataPreference {
    pub catalog_provider: Option<String>,
    pub model_overrides: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BillingGateway {
    pub base_url: String,
    pub api_key: String,
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupOverride {
    pub models: Vec<String>,
    pub display_name: String,
    pub api_mode: Option<Wire>,
    pub billing_api_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    ChatCompletions,
    AnthropicMessages,
    CodexResponses,
}

impl Wire {
    pub const ALL: [Self; 3] = [
        Self::ChatCompletions,
        Self::AnthropicMessages,
        Self::CodexResponses,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::AnthropicMessages => "anthropic_messages",
            Self::CodexResponses => "codex_responses",
        }
    }
}

impl std::fmt::Display for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<Wire> for Protocol {
    fn from(wire: Wire) -> Self {
        match wire {
            Wire::ChatCompletions => Self::OpenAi,
            Wire::AnthropicMessages => Self::Anthropic,
            Wire::CodexResponses => Self::Responses,
        }
    }
}

impl CliproxyApiOptions {
    pub(crate) fn from_env() -> Option<Self> {
        let raw = crate::environment::var_os(SETTINGS_ENV)?;
        let parsed = raw
            .to_str()
            .filter(|raw| raw.len() <= MAX_SETTINGS_BYTES)
            .and_then(|raw| serde_json::from_str(raw).ok());
        Some(parsed.unwrap_or(Self {
            invalid_env: true,
            ..Self::default()
        }))
    }

    pub fn validate(&self, client_key: &str) -> Result<()> {
        if let Some(error) = self.imported.as_ref().and_then(|profile| profile.error.as_deref()) {
            anyhow::bail!("{error}");
        }
        ensure!(
            !self.invalid_env,
            "Invalid CLIProxyAPI settings JSON in {SETTINGS_ENV}"
        );
        ensure!(
            self.groups.len() <= 32 && serde_json::to_vec(self)?.len() <= MAX_SETTINGS_BYTES,
            "CLIProxyAPI settings exceed the size limit"
        );
        let management = self.management_api_key.trim();
        ensure!(
            HeaderValue::from_str(management).is_ok(),
            "Invalid CLIProxyAPI management key"
        );
        ensure!(
            management.is_empty() || management != client_key.trim(),
            "Use a separate CLIProxyAPI management key"
        );
        let check_billing_key = |key: &str| -> Result<()> {
            let key = key.trim();
            ensure!(
                !key.is_empty() && HeaderValue::from_str(key).is_ok(),
                "Enter a valid billing gateway API key"
            );
            ensure!(
                key != client_key.trim() && key != management,
                "Use a billing key separate from the CLIProxyAPI keys"
            );
            Ok(())
        };
        if let Some(billing) = &self.billing {
            root(&billing.base_url).map_err(|_| {
                anyhow!("Use an HTTPS or private HTTP billing gateway URL without credentials, query, or fragment")
            })?;
            if self.imported.is_none() || !billing.api_key.trim().is_empty() {
                check_billing_key(&billing.api_key)?;
            }
        }
        for (name, group) in &self.groups {
            ensure!(valid_group(name), "Invalid CLIProxyAPI group name");
            group.validate()?;
            if !group.billing_api_key.trim().is_empty() {
                ensure!(
                    self.billing.is_some(),
                    "Add a billing gateway before setting a group billing key"
                );
                check_billing_key(&group.billing_api_key)?;
            }
        }
        Ok(())
    }

    pub fn billing_key(&self, group: Option<&str>) -> Option<&str> {
        let billing = self.billing.as_ref()?;
        let override_key = group
            .and_then(|name| self.groups.get(name))
            .map(|group| group.billing_api_key.trim())
            .filter(|key| !key.is_empty());
        if group.is_some_and(|name| {
            self.imported.as_ref().is_some_and(|profile| profile.group_key_envs.contains_key(name))
        }) {
            return override_key;
        }
        override_key.or_else(|| {
            let key = billing.api_key.trim();
            (!key.is_empty()).then_some(key)
        })
    }

    pub fn source_client_key<'a>(&self, key: &'a str) -> Result<&'a str> {
        let key = key.trim();
        if let Some(profile) = &self.imported
            && key.is_empty() && !profile.source_key_env.is_empty()
        {
            anyhow::bail!("Set {} to a valid CLIProxyAPI client key", profile.source_key_env);
        }
        Ok(key)
    }

    pub(crate) fn inference_billing_key(&self, group: Option<&str>) -> Result<&str> {
        self.billing_key(group).ok_or_else(|| {
            let variable = self.imported.as_ref().and_then(|profile| {
                group.and_then(|name| profile.group_key_envs.get(name))
                    .or(profile.billing_key_env.as_ref())
            });
            match variable.filter(|name| !name.is_empty()) {
                Some(name) => anyhow!("Set {name} to a valid billing gateway key for the selected route"),
                None => anyhow!("Set a valid billing gateway key for the selected route"),
            }
        })
    }

    pub(crate) fn require_group(&self, group: Option<&str>) -> Result<()> {
        if let Some(error) = group.and_then(|name| self.imported.as_ref()?.group_errors.get(name)) {
            anyhow::bail!("{error}");
        }
        Ok(())
    }

    pub fn selected_route(&self, model: &str, group: Option<&str>) -> Option<&ImportedSelection> {
        let route = self.imported.as_ref()?.selected.as_ref()?;
        (route.group.as_deref() == group
            && route.model.as_deref().is_none_or(|chosen| chosen == model))
            .then_some(route)
    }

    pub fn group_label<'a>(&'a self, name: &'a str) -> &'a str {
        self.groups
            .get(name)
            .map(|group| group.display_name.trim())
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| crate::models::provider_group_label(name))
    }

    pub(crate) fn secrets(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.management_api_key.as_str())
            .chain(self.billing.iter().map(|billing| billing.api_key.as_str()))
            .chain(
                self.groups
                    .values()
                    .map(|group| group.billing_api_key.as_str()),
            )
    }
}

impl GroupOverride {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.display_name.len() <= 128 && !self.display_name.chars().any(char::is_control),
            "Enter a group display name up to 128 characters"
        );
        ensure!(
            self.models.len() <= 64,
            "Use up to 64 patterns per CLIProxyAPI group"
        );
        for pattern in &self.models {
            ensure!(
                !pattern.is_empty() && pattern.len() <= 1024 && glob::Pattern::new(pattern).is_ok(),
                "Invalid CLIProxyAPI model pattern"
            );
        }
        Ok(())
    }
}

pub fn valid_group(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

pub(crate) fn validate_url(raw: &str) -> Result<Url> {
    let url = crate::provider::parse_url(raw)?;
    ensure!(
        url.scheme() == "https"
            || url.scheme() == "http"
                && url.host_str().is_some_and(|host| {
                    host.trim_matches(['[', ']'])
                        .parse::<IpAddr>()
                        .map_or(true, private_address)
                }),
        "Use HTTPS or an HTTP address on a private network"
    );
    Ok(url)
}

fn private_address(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_private() || ip.is_loopback() || first == 100 && (64..=127).contains(&second)
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    }
}

fn private_dns(addresses: Vec<SocketAddr>) -> io::Result<Addrs> {
    if addresses.is_empty()
        || !addresses
            .iter()
            .all(|address| private_address(address.ip()))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "HTTP DNS must resolve only to private addresses",
        ));
    }
    Ok(Box::new(addresses.into_iter()))
}

struct PrivateHttpDns {
    https_only: BTreeSet<String>,
}

fn dns_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

impl Resolve for PrivateHttpDns {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let private = !self.https_only.contains(&dns_host(&host));
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if private {
                Ok(private_dns(addresses)?)
            } else {
                Ok(Box::new(addresses.into_iter()) as Addrs)
            }
        })
    }
}

pub(crate) fn direct_client(
    builder: ClientBuilder,
    source: &str,
    inference: &Url,
) -> Result<ClientBuilder> {
    let source = validate_url(source)?;
    let builder = builder.no_proxy();
    if source.scheme() == "https" && inference.scheme() == "https" {
        return Ok(builder);
    }
    let endpoints = [&source, inference];
    let hosts = |scheme| {
        endpoints
            .into_iter()
            .filter(move |url| url.scheme() == scheme)
            .filter_map(|url| url.host_str().map(dns_host))
    };
    let http: BTreeSet<_> = hosts("http").collect();
    let https_only = hosts("https").filter(|host| !http.contains(host)).collect();
    // The resolver returns the checked answers directly to the connector.
    Ok(builder.dns_resolver(Arc::new(PrivateHttpDns { https_only })))
}

pub fn root(base_url: &str) -> Result<Url> {
    let mut url = validate_url(base_url)?;
    let path = url.path().trim_end_matches('/');
    let base = ["/chat/completions", "/messages", "/responses", "/models"]
        .iter()
        .find_map(|suffix| {
            path.strip_suffix(suffix)
                .filter(|base| base.ends_with("/v1"))
        })
        .unwrap_or(path);
    let root = base.strip_suffix("/v1").unwrap_or(base).to_owned();
    url.set_path(&root);
    Ok(url)
}

pub fn url(root: &Url, suffix: &str) -> Url {
    let mut url = root.clone();
    url.set_path(&format!("{}{suffix}", root.path().trim_end_matches('/')));
    url
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, ProviderKind, credentials::EndpointStore};

    #[test]
    fn cpa_scopes_private_http_for_saved_source_and_billing() {
        for address in [
            "127.0.0.1",
            "10.23.1.5",
            "172.31.10.1",
            "192.168.16.1",
            "100.64.0.1",
            "[::1]",
            "[fc11::2]",
            "[::ffff:192.168.1.1]",
        ] {
            assert!(
                root(&format!("http://{address}:8317/v1")).is_ok(),
                "{address}"
            );
        }
        for address in [
            "1.1.1.1",
            "100.128.1.1",
            "169.254.169.254",
            "[fe80::2]",
            "[::ffff:8.8.8.8]",
        ] {
            assert!(
                root(&format!("http://{address}:8317/v1")).is_err(),
                "{address}"
            );
            assert!(
                root(&format!("https://{address}:8317/v1")).is_ok(),
                "{address}"
            );
        }
        let config = Config {
            base_url: "http://192.168.16.1:8317/v1".into(),
            model: "devin/sonnet".into(),
            api_key: "fixture-cpa-source".into(),
            kind: ProviderKind::CliProxyApi,
            commandcode_env_zdr: None,
            cliproxyapi: Some(Arc::new(CliproxyApiOptions {
                billing: Some(BillingGateway {
                    base_url: "http://[fd11::2]:8090/v1".into(),
                    api_key: "fixture-cpa-billing".into(),
                }),
                ..Default::default()
            })),
        };
        let dir = tempfile::tempdir().unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        store.save(Some("lan"), "Local CPA", &config).unwrap();
        let reloaded = store.config("lan").unwrap();
        reloaded.validate().unwrap();
        assert_eq!(reloaded.base_url, config.base_url);
        assert_eq!(
            reloaded.openai_chat_url().unwrap().host_str(),
            Some("[fd11::2]")
        );
        assert!(
            Config {
                kind: ProviderKind::Auto,
                ..reloaded
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn cpa_dns_pins_all_checked_addresses_and_refuses_mixed_answers() {
        let local: SocketAddr = "192.168.1.1:0".parse().unwrap();
        let ula: SocketAddr = "[fd11::7]:0".parse().unwrap();
        let public: SocketAddr = "8.8.8.8:0".parse().unwrap();
        let link_local: SocketAddr = "[fe80::1]:0".parse().unwrap();
        assert_eq!(
            private_dns(vec![local, ula]).unwrap().collect::<Vec<_>>(),
            [local, ula]
        );
        assert!(private_dns(vec![local, public]).is_err());
        assert!(private_dns(vec![local, link_local]).is_err());
        assert!(private_dns(Vec::new()).is_err());
    }
}
