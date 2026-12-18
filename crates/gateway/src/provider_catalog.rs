//! Scoped endpoint choices used by the native model picker and session authority.
use super::{Config, RpcError, Shared, provider_label};
use anyhow::{Context, Result, ensure};
use mercury_engine::{ProviderKind, cliproxyapi::{CliproxyApiOptions, ImportedProfile}, credentials::EndpointStore, inference::{InferenceTarget, ProviderRoute}, models};
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, path::Path, sync::Arc};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ModelEndpoint {
    /// An absent ID binds the selection to the gateway's configured provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    scope: [u8; 32],
}

pub(super) const PROVIDER_CHANGED: &str = "The selected provider changed. Select it again.";

fn scope(config: &Config) -> Option<[u8; 32]> {
    let root = models::cliproxyapi_endpoint_key(config)?;
    let credentials = models::cliproxyapi_scope(config)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(root.as_bytes());
    digest.update(&credentials);
    digest.finish().as_ref().try_into().ok()
}

fn admission_scope(config: &Config) -> Option<[u8; 32]> {
    if config.kind == ProviderKind::CliProxyApi {
        return scope(config);
    }
    let endpoint = mercury_engine::credentials::scope_for(&config.base_url, config.kind).ok()?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(b"admitted-provider-v1\0");
    digest.update(endpoint.as_bytes());
    digest.update(b"\0");
    digest.update(config.api_key.trim().as_bytes());
    digest.finish().as_ref().try_into().ok()
}

impl ModelEndpoint {
    pub(super) fn new(id: Option<String>, config: &Config) -> Result<Self> {
        let scope = admission_scope(config).context("Invalid provider endpoint")?;
        Ok(Self { id, scope })
    }

    pub(super) fn load(&self, home: &Path, current: &Config) -> Result<Config> {
        let config = match &self.id {
            Some(id) => EndpointStore::open(&home.join("providers"))?.config(id)?,
            None => current.clone(),
        };
        ensure!(admission_scope(&config) == Some(self.scope), "{PROVIDER_CHANGED}");
        Ok(config)
    }
}

pub(super) fn changed_provider(model: String) -> Config {
    let mut settings = CliproxyApiOptions::default();
    settings.imported = Some(ImportedProfile {
        error: Some(PROVIDER_CHANGED.into()),
        ..Default::default()
    });
    Config {
        kind: ProviderKind::CliProxyApi,
        model,
        cliproxyapi: Some(Arc::new(settings)),
        ..Default::default()
    }
}

pub(super) struct Entry {
    pub id: String,
    pub name: String,
    pub config: Config,
}

pub(super) fn is_listed_endpoint(id: &str, kind: ProviderKind) -> bool {
    !matches!(id, "current" | "cpa-current")
        && (kind == ProviderKind::CliProxyApi || kind.uses_catalog_route())
}

pub(super) fn entries(home: &Path) -> Result<Vec<Entry>> {
    let snapshot = EndpointStore::open(&home.join("providers"))?.snapshot()?;
    Ok(snapshot
        .profiles()
        .into_iter()
        .filter(|profile| is_listed_endpoint(&profile.id, profile.kind))
        .filter_map(|profile| {
            let config = snapshot.config(&profile.id).ok()?;
            Some(Entry {
                id: profile.id,
                name: profile.name,
                config,
            })
        })
        .collect())
}

pub(super) struct Selection {
    pub endpoint: Option<ModelEndpoint>,
    pub group: Option<String>,
    pub config: Config,
}

impl Selection {
    pub(super) fn admission_endpoint(&self) -> Result<ModelEndpoint> {
        match &self.endpoint {
            Some(endpoint) => Ok(endpoint.clone()),
            None => ModelEndpoint::new(None, &self.config),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct DefaultModel {
    endpoint: Option<ModelEndpoint>,
    scope: [u8; 32],
    model: String,
    group: Option<String>,
}

pub(super) fn profile_model(home: &Path, provider: &Config) -> Selection {
    let file = home.join("default-cpa-model.json");
    let saved: Option<DefaultModel> = fs::File::open(file)
        .ok()
        .and_then(|file| serde_json::from_reader(file.take(4096)).ok());
    if let Some(saved) = saved {
        let config = match &saved.endpoint {
            Some(endpoint) => endpoint.load(home, provider).ok(),
            None => Some(provider.clone()),
        };
        if let Some(mut config) = config
            && scope(&config) == Some(saved.scope)
        {
            config.model = saved.model;
            if InferenceTarget::Chat.resolve(home,
                Some(&ProviderRoute::new(config.clone(), saved.group.clone())), None).is_err() {
                return Selection { endpoint: saved.endpoint, group: saved.group,
                    config: changed_provider(config.model) };
            }
            return Selection {
                endpoint: saved.endpoint,
                group: saved.group,
                config,
            };
        }
        return Selection {
            endpoint: saved.endpoint,
            group: saved.group,
            config: changed_provider(saved.model),
        };
    }
    let mut route = Selection {
        endpoint: None,
        group: None,
        config: provider.clone(),
    };
    if route.config.kind == ProviderKind::CliProxyApi
        && let Some(entry) = models::configured_cliproxyapi(home)
            .into_iter()
            .find(|entry| entry.preferred && scope(&entry.config) == scope(&route.config))
    {
        route.group = entry.default_group;
        route.endpoint = ModelEndpoint::new(Some(entry.id), &route.config).ok();
    }
    route
}

impl Shared {
    pub(super) fn profile_model(&self) -> Selection {
        profile_model(self.library.root(), &self.provider())
    }

    pub(super) fn save_profile_model(&self, route: Selection) -> Result<()> {
        use std::io::Write;
        let saved = DefaultModel {
            scope: scope(&route.config)
                .context("Select a CLIProxyAPI model as the profile default")?,
            endpoint: route.endpoint,
            model: route.config.model,
            group: route.group,
        };
        let root = self.library.root();
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut file, &saved)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(root.join("default-cpa-model.json"))?;
        Ok(())
    }

    pub(super) fn select_model_provider(
        &self,
        name: &str,
        allow_saved: bool,
    ) -> Result<Selection, RpcError> {
        let mut current = self.profile_model();
        if name.is_empty()
            || matches!(name, "current" | "cpa-current")
            || name == provider_label(&current.config)
        {
            return Ok(current);
        }
        if let Some(group) = name.strip_prefix("cpa-current-")
            && current.config.kind == ProviderKind::CliProxyApi
            && mercury_engine::cliproxyapi::valid_group(group)
        {
            current.group = Some(group.into());
            InferenceTarget::Chat.resolve_catalog(self.library.root(),
                Some(&ProviderRoute::new(current.config.clone(), current.group.clone())))
                .map_err(|error| RpcError::unsupported(&error.to_string()))?;
            return Ok(current);
        }
        if !allow_saved {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "Saved providers require the private profile client",
            ));
        }
        let target = if name.starts_with("endpoint:") {
            InferenceTarget::parse(name)
        } else {
            Ok(InferenceTarget::Endpoint(name.to_owned()))
        }.map_err(|error| RpcError::unsupported(&error.to_string()))?;
        let route = target.resolve_catalog(self.library.root(), None)
            .map_err(|error| RpcError::unsupported(&error.to_string()))?;
        let id = route.endpoint_id.context("Missing saved endpoint identity")
            .map_err(RpcError::internal)?;
        let config = route.config;
        let group = route.group;
        if config.kind != ProviderKind::CliProxyApi && !config.kind.uses_catalog_route() {
            return Err(RpcError::unsupported(
                "This saved endpoint has no native provider selection",
            ));
        }
        Ok(Selection {
            endpoint: Some(ModelEndpoint::new(Some(id), &config).map_err(RpcError::internal)?),
            group,
            config,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save(home: &Path, id: &str, name: &str, kind: ProviderKind, base: &str) {
        let vault = EndpointStore::open(&home.join("providers")).unwrap();
        let config = Config { base_url: base.into(), model: "m".into(), api_key: "key".into(), kind, ..Default::default() };
        // The endpoint store seals keys with a profile marker in tests.
        if !home.join("providers/.sealed-in-tests").exists() {
            fs::write(home.join("providers/.sealed-in-tests"), []).unwrap();
        }
        vault.save(Some(id), name, &config).unwrap();
    }

    #[test]
    fn entries_include_saved_commandcode_and_opencode_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "cc", "Command Code", ProviderKind::CommandCode, "https://api.commandcode.ai/provider/v1");
        save(dir.path(), "go", "Go", ProviderKind::OpenCodeGo, "https://opencode.ai/inference/go");
        save(dir.path(), "plain", "Plain", ProviderKind::Auto, "https://example.test/v1");
        let list = entries(dir.path()).unwrap();
        assert!(list.iter().any(|entry| entry.id == "cc"));
        assert!(list.iter().any(|entry| entry.id == "go"), "the pre-existing OpenCode Go gap is closed");
        assert!(!list.iter().any(|entry| entry.id == "plain"), "generic endpoints stay out of the native picker");
    }
}
