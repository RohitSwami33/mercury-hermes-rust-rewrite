//! A credential pool is an explicit list of saved keys for one exact model
//! and destination. Never discover members by host or copy a key to another URL.
use super::*;
use crate::{
    credentials::{EndpointStore, scope_for},
    settings::ProfileSettings,
};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialPool {
    pub base_url: String,
    pub model: String,
    /// First eligible endpoint wins on every turn, even in an existing session.
    pub endpoints: Vec<String>,
}

impl CredentialPool {
    pub(crate) fn validate(&self) -> Result<()> {
        let scope = scope_for(&self.base_url, ProviderKind::Auto)?;
        ensure!(
            self.base_url == scope
                && !crate::portal::is_portal(&scope)
                && crate::accounts::for_base_url(&scope).is_none(),
            "Use a canonical API-key endpoint for the credential pool"
        );
        ensure!(
            !self.model.trim().is_empty()
                && self.model == self.model.trim()
                && self.model.len() <= 256
                && !self.model.chars().any(char::is_control),
            "Choose one model for the credential pool"
        );
        ensure!(
            (2..=8).contains(&self.endpoints.len()),
            "Choose two to eight saved endpoints"
        );
        let mut ids = HashSet::new();
        for id in &self.endpoints {
            ensure!(
                !id.is_empty()
                    && id.len() <= 200
                    && id
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
                    && ids.insert(id),
                "Use distinct saved endpoint IDs in the credential pool"
            );
        }
        Ok(())
    }

    pub(crate) fn matches(&self, config: &Config) -> bool {
        config.kind == ProviderKind::Auto
            && config.model.trim() == self.model
            && scope_for(&config.base_url, config.kind).is_ok_and(|scope| scope == self.base_url)
    }

    pub(super) fn routes(&self) -> Vec<FallbackProvider> {
        self.endpoints
            .iter()
            .map(|id| FallbackProvider {
                provider: format!("endpoint:{id}"),
                model: self.model.clone(),
                provider_group: None,
                api_mode: None,
                base_url: None,
            })
            .collect()
    }
}

pub(crate) struct Member {
    pub id: String,
    profile: PathBuf,
}

impl Member {
    pub(super) fn new(profile: &Path, id: String) -> Self {
        Self {
            id,
            profile: profile.to_owned(),
        }
    }

    /// A member might be removed, re-keyed or revoked while a tool is running.
    /// Never retry a captured key after the operator changes this profile.
    pub(crate) fn check(&self, config: &Config) -> Result<()> {
        let settings = ProfileSettings::load(&self.profile)?;
        ensure!(
            settings
                .credential_pool
                .as_ref()
                .is_some_and(|pool| pool.matches(config) && pool.endpoints.contains(&self.id)),
            "Credential pool membership changed"
        );
        let store = EndpointStore::open(&self.profile.join("providers"))?;
        ensure!(
            store.pool_config(&self.id)? == *config,
            "Pooled credential changed"
        );
        Ok(())
    }

    pub(crate) fn reject(&self, config: &Config) -> Result<()> {
        EndpointStore::open(&self.profile.join("providers"))?.reject_pool_key(config)
    }
}

impl Chain {
    pub(crate) fn use_pool(&mut self, pool: &CredentialPool) {
        // A pool is credential-only. An empty pool must never fall through
        // to the raw key passed at session creation or a different model.
        self.remaining = pool.routes().into_iter();
        self.pooled = true;
    }

    pub(super) async fn next_member(
        &mut self,
        profile: &Path,
        seen: &mut HashSet<[u8; 32]>,
    ) -> Option<Provider> {
        let store = EndpointStore::open(&profile.join("providers")).ok()?;
        let scope = scope_for(&self.primary.base_url, self.primary.kind).ok()?;
        for route in self.remaining.by_ref() {
            let id = route.provider.strip_prefix("endpoint:")?;
            let Ok(config) = store.pool_config(id) else {
                continue;
            };
            if config.kind != self.primary.kind
                || config.base_url != scope
                || config.model != self.primary.model.trim()
                || config.api_key.is_empty()
            {
                continue;
            }
            let Ok(provider) = Provider::new_with_options(config.clone(), self.options.clone())
            else {
                continue;
            };
            let identity = provider.route_identity();
            if seen.contains(&identity) || cooling(&provider.cooldown_identity()) {
                continue;
            }
            let Ok(rule) = self
                .routing
                .check_candidate_access(&route, &config, self.options.zdr)
            else {
                continue;
            };
            let catalog = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                crate::models::discover(config.clone()),
            )
            .await;
            // A provider that returns a catalog must include this model.
            // Without the catalog we cannot establish eligibility for a new key.
            let Some(model) = catalog
                .ok()
                .and_then(Result::ok)
                .and_then(|models| models.into_iter().find(|model| model.id == config.model))
            else {
                continue;
            };
            if self.required.check_model(&model).is_err()
                || check_candidate_cost(&rule, &config, Some(&model)).is_err()
            {
                continue;
            }
            let member = Member::new(profile, id.to_owned());
            if member.check(&config).is_err() {
                continue;
            }
            seen.insert(identity);
            let protected = self
                .primary
                .credential_values()
                .map(str::to_owned)
                .collect();
            return Some(
                provider
                    .with_fallback_pdf(model.supports_pdf)
                    .with_pool_member(member)
                    .protect_fallback(protected),
            );
        }
        self.skipped
            .push("no eligible saved credential for this model and profile".into());
        None
    }
}

#[cfg(test)]
mod tests;
