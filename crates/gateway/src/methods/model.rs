//! Per-provider API-key verbs (`model.save_key`, `model.disconnect`): the
//! stock contract's slug-keyed credential door over Mercury's sealed
//! endpoint store. Keys are write-only here: trimmed by the engine's
//! credential rules, sealed at rest by the store, and never present in a
//! response, an error message, or a log line this module produces.
//!
//! Rotation semantics: admission scopes bind a session (and each receipt)
//! to the endpoint and key it was admitted under, so a rotated key would
//! otherwise fence every endpoint-bound session as provider-changed. A
//! rotation therefore re-mints each affected session's endpoint scope
//! from the newly saved credential and persists it, loaded and not yet
//! loaded alike. Idle sessions take the new key at once; a running
//! session keeps its turn's credential and records the rotation as
//! pending, applied when the turn ends (worker loop) or at the next
//! admission, whichever comes first. Receipts admitted before the
//! rotation keep the scope they were admitted under. Rotating the
//! gateway-wide active provider is additionally busy-gated like
//! `provider.set` (see `provider::provider_busy`), so its pending path
//! is normally unreachable; endpoint-targeted rotations are not gated
//! and rely on the pending mechanism.
use super::*;
use mercury_engine::credentials::{EndpointProfile, EndpointStore};

/// Same cap the remote provider settings path applies to a supplied key.
const MAX_KEY: usize = 4096;
const MAX_SLUG: usize = 128;

/// Fixed text for every store failure in these verbs. Engine error text
/// can embed file paths (and, for a passthrough bug, supplied values), so
/// no part of it is ever forwarded to the caller.
const STORE_FAILURE: &str = "Provider credentials could not be saved";

#[derive(Clone, PartialEq, Eq)]
enum KeyTarget {
    /// The gateway's active provider (the saved `active` endpoint, when one
    /// exists, otherwise the boot configuration).
    Current,
    /// A saved endpoint addressed by its store id (which, for a sole
    /// label-alias match, differs from the slug the caller supplied).
    Endpoint(String),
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

fn store_failure() -> RpcError {
    RpcError::invalid(STORE_FAILURE)
}

fn provider_changed() -> RpcError {
    RpcError::new(4001, "provider_changed", crate::provider_catalog::PROVIDER_CHANGED)
}

/// Whether a saved endpoint's provider label matches a slug. The stock
/// registry id for the OpenAI API is accepted beside Mercury's shorter
/// label for the same host.
fn profile_label_matches(slug: &str, profile: &EndpointProfile) -> bool {
    let config = Config {
        base_url: profile.base_url.clone(),
        kind: profile.kind,
        ..Default::default()
    };
    let label = provider_label(&config);
    slug == label || (slug == "openai-api" && label == "openai")
}

/// Resolve a stock slug to Mercury's credential identity, in order: an
/// exact saved-endpoint id first (the `active` record itself excepted,
/// which the reserved alias owns), then the reserved `current`/`active`
/// aliases for the gateway-wide provider, then the coarse provider-label
/// alias, which resolves only when exactly one saved endpoint carries
/// that label (the `active` record among them resolves to Current).
/// Zero matches and ambiguous matches both refuse identically, without
/// revealing how many saved endpoints a label matched.
fn resolve_key_target(slug: &str, saved: &[EndpointProfile]) -> Option<KeyTarget> {
    if slug != crate::provider::ACTIVE && saved.iter().any(|profile| profile.id == slug) {
        return Some(KeyTarget::Endpoint(slug.to_owned()));
    }
    if slug == "current" || slug == crate::provider::ACTIVE {
        return Some(KeyTarget::Current);
    }
    let mut matches = saved.iter().filter(|profile| profile_label_matches(slug, profile));
    match (matches.next(), matches.next()) {
        (Some(profile), None) => Some(
            if profile.id == crate::provider::ACTIVE {
                KeyTarget::Current
            } else {
                KeyTarget::Endpoint(profile.id.clone())
            },
        ),
        _ => None,
    }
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

/// The at-rest storage policy for `dir` as response fields: `sealed` when
/// the system credential store encrypts saved keys, `owner_only` when
/// they stay in owner-only files, so a plaintext-at-rest profile is
/// visible in the save response instead of silent. Asked off the async
/// workers because the first ask may wait on the system credential store.
async fn storage_fields(dir: PathBuf) -> Result<(String, Option<String>), RpcError> {
    let policy = blocking(move || Ok(mercury_engine::secret::policy(&dir))).await?;
    Ok(storage_field(policy))
}

pub(super) fn storage_field(
    policy: mercury_engine::secret::StoragePolicy,
) -> (String, Option<String>) {
    match policy {
        mercury_engine::secret::StoragePolicy::SystemStore => ("sealed".into(), None),
        mercury_engine::secret::StoragePolicy::OwnerOnlyFiles { reason } => {
            ("owner_only".into(), Some(reason.to_owned()))
        }
    }
}

fn insert_storage(response: &mut Value, storage: (String, Option<String>)) {
    response["storage"] = json!(storage.0);
    if let Some(reason) = storage.1 {
        response["storage_reason"] = json!(reason);
    }
}

/// The busy gate `provider.set` applies, shared verbatim through
/// `provider::provider_busy`: rotating or clearing the active provider
/// while turns, receipts, queued prompts, or scheduler claims are live
/// would strand that work on the old credential. Internal failures of
/// the check itself surface only as a fixed generic message.
fn ensure_provider_not_busy(
    shared: &Shared,
    sessions: &HashMap<String, Arc<LiveSession>>,
) -> Result<(), RpcError> {
    match crate::provider::provider_busy(shared, sessions) {
        Ok(true) => Err(RpcError::new(
            4001,
            "provider_busy",
            crate::provider::BUSY_MESSAGE,
        )),
        Ok(false) => Ok(()),
        Err(crate::provider::Error::Busy(message)) => {
            Err(RpcError::new(4001, "provider_busy", message))
        }
        Err(crate::provider::Error::Invalid(_) | crate::provider::Error::Internal(_)) => {
            Err(RpcError::internal(STORE_FAILURE))
        }
    }
}

/// Whether a session endpoint binding follows the credential a rotation
/// replaced: unbound and current-bound sessions follow the gateway-wide
/// provider; an id-bound session follows only its own endpoint.
fn rotation_relevant(
    rotation: &PendingKeyRotation,
    previous: &Config,
    endpoint: Option<&crate::provider_catalog::ModelEndpoint>,
) -> bool {
    let Some(endpoint) = endpoint else { return rotation.endpoint_id.is_none() };
    let matching_id = match &rotation.endpoint_id {
        None => endpoint.id.is_none() || endpoint.id.as_deref() == Some(crate::provider::ACTIVE),
        Some(id) => endpoint.id.as_deref() == Some(id),
    };
    // An older binding already fenced by an endpoint change must stay fenced.
    matching_id && crate::provider_catalog::ModelEndpoint::new(endpoint.id.clone(), previous)
        .is_ok_and(|scope| &scope == endpoint)
}

impl Shared {
    fn verify_active_credential_target(&self, current: &crate::provider::ProviderState) -> Result<(), RpcError> {
        let latest = lock(&self.provider);
        if *latest != *current {
            return Err(provider_changed());
        }
        Ok(())
    }

    /// Push a rotated (or cleared) credential into affected sessions.
    /// Callers hold the sessions lock. Each affected session's endpoint
    /// scope is re-minted from the rotation's credential and persisted
    /// (loaded sessions in memory and on disk, unloaded ones on disk),
    /// so the next admission loads the new key instead of fencing as
    /// provider-changed. Idle sessions take the key now; running ones
    /// record it as pending for turn end (see the module docs). Lock
    /// order per session: settings, config, view, pending rotation.
    fn rotate_key_locked(
        &self,
        sessions: &HashMap<String, Arc<LiveSession>>,
        previous: &Config,
        rotation: &PendingKeyRotation,
    ) {
        for session in sessions.values() {
            let mut settings = lock(&session.settings);
            let mut config = lock(&session.config);
            let view = lock(&session.view);
            if !rotation_relevant(rotation, previous, settings.model_endpoint.as_ref()) {
                continue;
            }
            if let Some(endpoint) = &mut settings.model_endpoint
                && let Ok(fresh) = crate::provider_catalog::ModelEndpoint::new(
                    endpoint.id.clone(),
                    &rotation.config,
                )
                && fresh != *endpoint
            {
                *endpoint = fresh;
                if let Err(error) = settings.save(&session.dir) {
                    eprintln!("Could not save the rotated session provider: {error:#}");
                }
            }
            if view.running {
                *lock(&session.pending_rotation) = Some(rotation.clone());
                continue;
            }
            *lock(&session.pending_rotation) = None;
            config.api_key.clone_from(&rotation.api_key);
            config.base_url.clone_from(&rotation.config.base_url);
            config.kind = rotation.config.kind;
        }
        // Sessions not loaded here keep their scope on disk; re-mint it
        // there too, or reopening one would fence it as provider-changed.
        if let Ok(summaries) = self.library.authority_sessions() {
            for summary in summaries {
                if sessions.contains_key(&summary.id) {
                    continue;
                }
                let Ok(mut settings) = Settings::read(&summary.directory) else {
                    continue;
                };
                let Some(endpoint) = &mut settings.model_endpoint else {
                    continue;
                };
                if !rotation_relevant(rotation, previous, Some(endpoint)) {
                    continue;
                }
                if let Ok(fresh) = crate::provider_catalog::ModelEndpoint::new(
                    endpoint.id.clone(),
                    &rotation.config,
                ) && fresh != *endpoint
                {
                    *endpoint = fresh;
                    if let Err(error) = settings.save(&summary.directory) {
                        eprintln!("Could not save the rotated session provider: {error:#}");
                    }
                }
            }
        }
    }

    /// `model.save_key`: seal `api_key` for `slug` and return the refreshed
    /// provider row plus the storage policy. Mirrors the stock handler's
    /// refusals: empty slug or key, unknown provider. The key is trimmed
    /// (the engine's credential normalization), capped like the provider
    /// settings path, and refused when it carries control characters.
    /// Saving for the active provider is busy-gated like `provider.set`;
    /// saving for a specific saved endpoint is not.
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
        let current = lock(&self.provider).clone();
        let providers_dir = self.library.root().join("providers");
        let vault = EndpointStore::open(&providers_dir).map_err(|_| store_failure())?;
        let saved = vault.list().map_err(|_| store_failure())?;
        let Some(target) = resolve_key_target(&slug, &saved) else {
            return Err(RpcError::new(
                4002,
                "unknown_provider",
                format!("unknown provider: {slug}"),
            ));
        };
        let storage = storage_fields(providers_dir).await?;
        let sessions = self.sessions.lock().await;
        let _admissions = lock(&self.admissions);
        let snapshot = vault.snapshot().map_err(|_| store_failure())?;
        let latest = snapshot.profiles();
        if resolve_key_target(&slug, &latest).as_ref() != Some(&target) {
            return Err(provider_changed());
        }
        match target {
            KeyTarget::Current => {
                self.verify_active_credential_target(&current)?;
                let name = latest
                    .iter()
                    .find(|profile| profile.id == crate::provider::ACTIVE)
                    .map_or_else(
                        || crate::provider::ACTIVE_NAME.to_owned(),
                        |profile| profile.name.clone(),
                    );
                let mut config = current.config.clone();
                config.api_key.clone_from(&key);
                ensure_provider_not_busy(self, &sessions)?;
                vault
                    .save(Some(crate::provider::ACTIVE), &name, &config)
                    .map_err(|_| store_failure())?;
                let (_, _, catalog_changed) = self.replace_provider(
                    config.clone(),
                    current.route,
                    crate::provider::Source::Profile,
                );
                self.rotate_key_locked(
                    &sessions,
                    &current.config,
                    &PendingKeyRotation {
                        endpoint_id: None,
                        api_key: key.clone(),
                        config: config.clone(),
                    },
                );
                if catalog_changed {
                    self.announce_catalog_change();
                }
                let mut response = json!({"provider": provider_row(&slug, &name, &config, true)});
                insert_storage(&mut response, storage);
                Ok(response)
            }
            KeyTarget::Endpoint(id) => {
                let profile = latest.iter().find(|profile| profile.id == id)
                    .expect("the current target names a saved endpoint");
                if !saved.iter().any(|prior| prior.id == id && prior.base_url == profile.base_url && prior.kind == profile.kind) {
                    return Err(provider_changed());
                }
                let previous = snapshot.config(&profile.id).map_err(|_| store_failure())?;
                let mut config = previous.clone();
                config.api_key.clone_from(&key);
                vault
                    .save(Some(&profile.id), &profile.name, &config)
                    .map_err(|_| store_failure())?;
                self.rotate_key_locked(
                    &sessions,
                    &previous,
                    &PendingKeyRotation {
                        endpoint_id: Some(profile.id.clone()),
                        api_key: key.clone(),
                        config: config.clone(),
                    },
                );
                if previous.api_key != config.api_key
                    && crate::provider_catalog::is_listed_endpoint(&profile.id, profile.kind)
                {
                    self.announce_catalog_change();
                }
                let mut response =
                    json!({"provider": provider_row(&slug, &profile.name, &config, false)});
                insert_storage(&mut response, storage);
                Ok(response)
            }
        }
    }

    /// `model.disconnect`: clear the saved key for `slug`. Like the stock
    /// handler this is not idempotent: when no credential is stored for the
    /// slug it refuses with `no credentials found`. An unknown slug holds
    /// no credential, so it lands on the same refusal. Disconnecting the
    /// active provider is busy-gated like `provider.set`; disconnecting a
    /// specific saved endpoint is not. When the active key came from the
    /// boot environment there is no saved record to clear, so an explicit
    /// cleared record is persisted instead, keeping the environment key
    /// from resurrecting on the next boot.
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
        let current = lock(&self.provider).clone();
        let vault = EndpointStore::open(&self.library.root().join("providers"))
            .map_err(|_| store_failure())?;
        let saved = vault.list().map_err(|_| store_failure())?;
        let target = resolve_key_target(&slug, &saved);
        let sessions = self.sessions.lock().await;
        let _admissions = lock(&self.admissions);
        let snapshot = vault.snapshot().map_err(|_| store_failure())?;
        let latest = snapshot.profiles();
        if resolve_key_target(&slug, &latest) != target {
            return Err(provider_changed());
        }
        let (cleared, name) = match target {
            Some(KeyTarget::Current) => {
                self.verify_active_credential_target(&current)?;
                let active = latest
                    .iter()
                    .find(|profile| profile.id == crate::provider::ACTIVE);
                let stored_held = active.is_some_and(|profile| profile.has_key);
                let name = active.map_or_else(
                    || provider_label(&current.config).to_owned(),
                    |profile| profile.name.clone(),
                );
                ensure_provider_not_busy(self, &sessions)?;
                let held = if active.is_some() {
                    let cleared_record = vault
                        .clear_credential(crate::provider::ACTIVE)
                        .map_err(|_| store_failure())?;
                    stored_held || cleared_record || !current.config.api_key.trim().is_empty()
                } else if !current.config.api_key.trim().is_empty() {
                    // Boot/environment key, no record yet: persist the
                    // cleared record so the next boot stays disconnected.
                    // The store refuses portal/OAuth configs, keeping
                    // account sign-in ownership of those tokens intact.
                    vault
                        .save_cleared(crate::provider::ACTIVE, crate::provider::ACTIVE_NAME, &current.config)
                        .map_err(|_| store_failure())?;
                    true
                } else {
                    false
                };
                if held {
                    let mut config = current.config.clone();
                    config.api_key.clear();
                    let (_, _, catalog_changed) = self.replace_provider(
                        config.clone(),
                        current.route,
                        crate::provider::Source::Profile,
                    );
                    self.rotate_key_locked(
                        &sessions,
                        &current.config,
                        &PendingKeyRotation {
                            endpoint_id: None,
                            api_key: String::new(),
                            config,
                        },
                    );
                    if catalog_changed || stored_held {
                        self.announce_catalog_change();
                    }
                }
                (held, name)
            }
            Some(KeyTarget::Endpoint(id)) => {
                let profile = latest.iter().find(|profile| profile.id == id)
                    .expect("the current target names a saved endpoint");
                if !saved.iter().any(|prior| prior.id == id && prior.base_url == profile.base_url && prior.kind == profile.kind) {
                    return Err(provider_changed());
                }
                let config = snapshot.config(&profile.id).map_err(|_| store_failure())?;
                let held = !config.api_key.trim().is_empty();
                let cleared = vault
                    .clear_credential(&profile.id)
                    .map_err(|_| store_failure())?;
                if held && !cleared {
                    // The store holds no record to clear: this endpoint is
                    // owned by the profile configuration file.
                    return Err(RpcError::invalid(
                        "Edit this CLIProxyAPI instance in config.yaml",
                    ));
                }
                if cleared {
                    let mut cleared_config = config.clone();
                    cleared_config.api_key.clear();
                    self.rotate_key_locked(
                        &sessions,
                        &config,
                        &PendingKeyRotation {
                            endpoint_id: Some(profile.id.clone()),
                            api_key: String::new(),
                            config: cleared_config,
                        },
                    );
                    if crate::provider_catalog::is_listed_endpoint(&profile.id, profile.kind) {
                        self.announce_catalog_change();
                    }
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
