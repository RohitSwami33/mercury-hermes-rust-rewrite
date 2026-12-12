//! Per-provider API-key verbs (`model.save_key`, `model.disconnect`): the
//! stock contract's slug-keyed credential door over Mercury's sealed
//! endpoint store. Keys are write-only here: trimmed by the engine's
//! credential rules, sealed at rest by the store, and never present in a
//! response, an error message, or a log line this module produces.
use super::*;
use mercury_engine::credentials::{EndpointProfile, EndpointStore};

/// Same cap the remote provider settings path applies to a supplied key.
const MAX_KEY: usize = 4096;
const MAX_SLUG: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyTarget {
    /// The gateway's active provider (the saved `active` endpoint, when one
    /// exists, otherwise the boot configuration).
    Current,
    /// A saved endpoint addressed by its store id.
    Endpoint,
}

fn keyed_params(params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if let Some(name) = object.keys().find(|name| !allowed.contains(&name.as_str())) {
        return Err(RpcError::invalid(format!("unsupported param: {name}")));
    }
    Ok(())
}

/// A slug is echoed in stock-shaped errors and results, so it must be a
/// bounded identifier first; anything else is refused without echoing it.
fn slug_is_safe(slug: &str) -> bool {
    !slug.is_empty() && slug.len() <= MAX_SLUG && !slug.chars().any(char::is_control)
}

fn store_failure(error: anyhow::Error, key: Option<&str>) -> RpcError {
    let text = format!("{error:#}");
    match key {
        Some(key) if !key.is_empty() && text.contains(key) => {
            RpcError::invalid("Provider credentials could not be saved")
        }
        _ => RpcError::invalid(text),
    }
}

/// Resolve a stock slug to Mercury's credential identity: `current`, the
/// saved-endpoint id `active`, and the active provider's label name the
/// boot provider; any other saved endpoint id names that endpoint. The
/// stock registry id for the OpenAI API is accepted beside Mercury's
/// shorter label for the same host.
fn resolve_key_target(
    slug: &str,
    current: &Config,
    saved: &[EndpointProfile],
) -> Option<KeyTarget> {
    let label = provider_label(current);
    if slug == "current"
        || slug == crate::provider::ACTIVE
        || slug == label
        || (slug == "openai-api" && label == "openai")
    {
        return Some(KeyTarget::Current);
    }
    saved.iter().any(|profile| profile.id == slug).then_some(KeyTarget::Endpoint)
}

fn provider_row(slug: &str, name: &str, config: &Config, is_current: bool) -> Value {
    let model = config.model.trim();
    let models: Vec<&str> = (!model.is_empty()).then_some(model).into_iter().collect();
    json!({
        "slug": slug,
        "name": name,
        "models": models,
        "total_models": models.len(),
        "is_current": is_current,
        "api_url": config.base_url,
        "authenticated": true,
    })
}

impl Shared {
    /// Push a rotated (or cleared) key into idle sessions that follow the
    /// gateway-wide provider. Endpoint-bound sessions load their key from
    /// the store when they need it, so they need no push.
    async fn rotate_session_keys(&self, api_key: &str) {
        let sessions = self.sessions.lock().await;
        for session in sessions.values() {
            // Match the lock order used by provider settings: settings,
            // config, view.
            let settings = lock(&session.settings);
            if settings.model_endpoint.is_some() {
                continue;
            }
            let mut config = lock(&session.config);
            let view = lock(&session.view);
            if view.running {
                continue;
            }
            config.api_key.clone_from(&api_key.to_owned());
        }
    }

    /// `model.save_key`: seal `api_key` for `slug` and return the refreshed
    /// provider row. Mirrors the stock handler's refusals: empty slug or
    /// key, unknown provider. The key is trimmed (the engine's credential
    /// normalization), capped like the provider settings path, and refused
    /// when it carries control characters.
    pub(crate) async fn model_save_key(&self, params: &Value) -> RpcResult {
        keyed_params(
            params,
            &["slug", "api_key", "session_id", "profile", "profile_id", "ref"],
        )?;
        // `session_id` is accepted for contract shape; this gateway serves
        // one profile, so it cannot redirect the save to another profile.
        let _ = optional_string(params, "session_id")?;
        let slug = required_string(params, "slug")?.trim();
        let supplied = required_string(params, "api_key")?.trim();
        if slug.is_empty() || supplied.is_empty() {
            return Err(RpcError::new(
                4001,
                "invalid_params",
                "slug and api_key are required",
            ));
        }
        if !slug_is_safe(slug) {
            return Err(RpcError::invalid("slug is invalid"));
        }
        if supplied.len() > MAX_KEY {
            return Err(RpcError::invalid("Enter an API key up to 4096 characters"));
        }
        if supplied.chars().any(char::is_control) {
            return Err(RpcError::invalid(
                "The provider API key contains invalid characters",
            ));
        }
        let slug = slug.to_owned();
        let key = supplied.to_owned();
        let current = self.provider();
        let vault = EndpointStore::open(&self.library.root().join("providers"))
            .map_err(|error| store_failure(error, Some(&key)))?;
        let saved = vault
            .list()
            .map_err(|error| store_failure(error, Some(&key)))?;
        let Some(target) = resolve_key_target(&slug, &current, &saved) else {
            return Err(RpcError::new(
                4002,
                "unknown_provider",
                format!("unknown provider: {slug}"),
            ));
        };
        match target {
            KeyTarget::Current => {
                let name = saved
                    .iter()
                    .find(|profile| profile.id == crate::provider::ACTIVE)
                    .map_or_else(
                        || crate::provider::ACTIVE_NAME.to_owned(),
                        |profile| profile.name.clone(),
                    );
                let mut config = current;
                config.api_key.clone_from(&key);
                vault
                    .save(Some(crate::provider::ACTIVE), &name, &config)
                    .map_err(|error| store_failure(error, Some(&key)))?;
                self.replace_provider(config.clone(), self.provider_route());
                self.rotate_session_keys(&key).await;
                Ok(json!({"provider": provider_row(&slug, &name, &config, true)}))
            }
            KeyTarget::Endpoint => {
                let profile = saved
                    .into_iter()
                    .find(|profile| profile.id == slug)
                    .expect("resolve_key_target only names a saved endpoint");
                let mut config = vault
                    .config(&profile.id)
                    .map_err(|error| store_failure(error, Some(&key)))?;
                config.api_key.clone_from(&key);
                vault
                    .save(Some(&profile.id), &profile.name, &config)
                    .map_err(|error| store_failure(error, Some(&key)))?;
                Ok(json!({"provider": provider_row(&slug, &profile.name, &config, false)}))
            }
        }
    }

    /// `model.disconnect`: clear the saved key for `slug`. Like the stock
    /// handler this is not idempotent: when no credential is stored for the
    /// slug it refuses with `no credentials found`. An unknown slug holds
    /// no credential, so it lands on the same refusal.
    pub(crate) async fn model_disconnect(&self, params: &Value) -> RpcResult {
        keyed_params(params, &["slug", "session_id", "profile", "profile_id", "ref"])?;
        let _ = optional_string(params, "session_id")?;
        let slug = required_string(params, "slug")?.trim();
        if slug.is_empty() {
            return Err(RpcError::new(4001, "invalid_params", "slug is required"));
        }
        if !slug_is_safe(slug) {
            return Err(RpcError::invalid("slug is invalid"));
        }
        let slug = slug.to_owned();
        let current = self.provider();
        let vault = EndpointStore::open(&self.library.root().join("providers"))
            .map_err(|error| store_failure(error, None))?;
        let saved = vault
            .list()
            .map_err(|error| store_failure(error, None))?;
        let (cleared, name) = match resolve_key_target(&slug, &current, &saved) {
            Some(KeyTarget::Current) => {
                let active = saved
                    .iter()
                    .find(|profile| profile.id == crate::provider::ACTIVE);
                let stored_held = active.is_some_and(|profile| profile.has_key);
                let cleared_record = if stored_held {
                    vault
                        .clear_credential(crate::provider::ACTIVE)
                        .map_err(|error| store_failure(error, None))?
                } else {
                    false
                };
                let held = !current.api_key.trim().is_empty() || cleared_record;
                if held {
                    let mut config = current.clone();
                    config.api_key.clear();
                    self.replace_provider(config, self.provider_route());
                    self.rotate_session_keys("").await;
                }
                let name = active.map_or_else(
                    || provider_label(&current).to_owned(),
                    |profile| profile.name.clone(),
                );
                (held, name)
            }
            Some(KeyTarget::Endpoint) => {
                let profile = saved
                    .into_iter()
                    .find(|profile| profile.id == slug)
                    .expect("resolve_key_target only names a saved endpoint");
                let config = vault
                    .config(&profile.id)
                    .map_err(|error| store_failure(error, None))?;
                let held = !config.api_key.trim().is_empty();
                let cleared = vault
                    .clear_credential(&profile.id)
                    .map_err(|error| store_failure(error, None))?;
                if held && !cleared {
                    // The store holds no record to clear: this endpoint is
                    // owned by the profile configuration file.
                    return Err(RpcError::invalid(
                        "Edit this CLIProxyAPI instance in config.yaml",
                    ));
                }
                (cleared, profile.name.clone())
            }
            None => (false, slug.clone()),
        };
        if !cleared {
            return Err(RpcError::new(
                4005,
                "no_credentials",
                format!("no credentials found for {slug}"),
            ));
        }
        Ok(json!({"slug": slug, "name": name, "disconnected": true}))
    }
}
