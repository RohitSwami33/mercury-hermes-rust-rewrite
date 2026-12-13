//! AI pet generation (`pet.generate` / `pet.hatch` / `pet.cancel`) over
//! the engine substrate (`mercury_engine::petgen`): `pet.generate` draws
//! candidate base looks and parks them with their concept, style, and
//! provider resolution under an opaque token on `Shared.pet_gen`;
//! `pet.hatch` turns the chosen draft into a full sheet and installs it
//! (never activating it — `pet.select` adopts, per the contract);
//! `pet.cancel` fences the in-flight operation for a token.
//!
//! The token registry is capped and expiring like the OAuth pending
//! flows: at most [`MAX_PET_GEN_TOKENS`] records, each living
//! [`PET_GEN_TTL`]. Inserting past the cap evicts the oldest record and
//! cancels its handle. A record is removed only when its hatch installs
//! successfully or its generation fails, so a failed hatch leaves the
//! drafts hatchable again and a failed install leaves no directory and
//! no active-record change.
//!
//! Divergence from the published contract, stated plainly: upstream
//! streams `pet.generate.progress` / `pet.hatch.progress` notifications
//! per session. These are profile-scoped calls with no live session;
//! the gateway's emit path is per attached session, so there is no
//! peer to publish to here. The synchronous results still carry the
//! drafts and the hatched pet payload. Cancellation stays reachable:
//! `pet.hatch` accepts a caller-chosen `cancelToken`, and
//! `pet.cancel` with that token (or the generate token) fences the
//! running operation; the generate token itself is only known to the
//! caller once `pet.generate` returns, so it cannot fence that same
//! call — the same limit the missing progress frame imposes.
use super::*;
use base64::Engine as _;
use std::collections::{BTreeMap, HashMap};

// Inlined pet-store helpers (the `pet.*` read/select verbs own the
// canonical `mercury_engine::pet` module; generation needs only these):
const FRAME_W: u32 = mercury_engine::petgen::CELL_W;
const FRAME_H: u32 = mercury_engine::petgen::CELL_H;
const LEGACY_FRAMES: u32 = 6;
const CODEX_ROWS: [&str; 9] = ["idle", "running-right", "running-left", "waving", "jumping", "failed", "waiting", "running", "review"];
const LEGACY_ROWS: [&str; 8] = ["idle", "wave", "run", "failed", "review", "jump", "extra1", "extra2"];

fn slug_valid(slug: &str) -> bool {
    if slug.is_empty()
        || slug.len() > 120
        || !slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return false;
    }
    let lower = slug.to_ascii_lowercase();
    if lower == "active" || matches!(lower.as_str(), "con" | "prn" | "aux" | "nul") {
        return false;
    }
    let bytes = lower.as_bytes();
    let is_device_port = bytes.len() == 4
        && (bytes.starts_with(b"com") || bytes.starts_with(b"lpt"))
        && matches!(bytes[3], b'1'..=b'9');
    !is_device_port
}

fn pets_dir(root: &std::path::Path) -> std::path::PathBuf {
    root.join("pets")
}

fn revision(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn taxonomy(rows_present: u32) -> Vec<&'static str> {
    if rows_present as usize >= CODEX_ROWS.len() {
        CODEX_ROWS.to_vec()
    } else {
        LEGACY_ROWS.iter().take(rows_present as usize).copied().collect()
    }
}

fn frame_geometry(width: u32, height: u32) -> (Vec<&'static str>, Vec<u32>) {
    let rows_present = height / FRAME_H;
    let cols = (width / FRAME_W).max(1);
    let states = taxonomy(rows_present);
    let counts = if rows_present as usize >= CODEX_ROWS.len() {
        mercury_engine::petgen::ROWS.iter().map(|&(_, _, n)| n.min(cols)).collect()
    } else {
        vec![LEGACY_FRAMES.min(cols); states.len()]
    };
    (states, counts)
}

fn configured_portal_image_config(provider: &Config, portal_provider: bool) -> Option<Config> {
    (portal_provider && !provider.api_key.trim().is_empty()).then(|| provider.clone())
}

/// Registry cap for `pet.generate` tokens awaiting hatch.
pub(super) const MAX_PET_GEN_TOKENS: usize = 16;
/// How long a generate token (and its drafts) stays hatchable.
pub(super) const PET_GEN_TTL: Duration = Duration::from_secs(900);
/// Largest `count` of drafts one `pet.generate` may ask for.
const PET_GEN_MAX_COUNT: usize = 6;
/// Largest decoded `referenceImage` accepted for grounding.
const PET_REFERENCE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Largest prompt/concept text accepted, in bytes.
const PET_GEN_MAX_PROMPT_BYTES: usize = 8192;
/// Largest hatched sheet handed back base64-encoded, matching the
/// `pet.info` payload bound in `pets.rs`.
const PET_HATCH_BASE64_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Marker the install closure bails with when the slug target appeared
/// between the pre-install recheck and the rename; never sent to callers.
const PET_SLUG_EXISTS: &str = "hatched pet slug already exists";

fn gen_reject_unknown(params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(RpcError::invalid(format!("Unknown pet generation parameter {key}")));
    }
    Ok(())
}

fn gen_cancelled() -> RpcError {
    RpcError::new(499, "cancelled", "Pet generation was cancelled")
}

fn gen_internal(message: &'static str) -> RpcError {
    RpcError::new(-32603, "internal_error", message)
}

fn gen_conflict(message: &'static str) -> RpcError {
    RpcError::new(4409, "pet_conflict", message)
}

/// Monotonic hatch-owner identities (never 0, the "no hatch" mark).
static HATCH_OWNER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Drop expired token records; called on every registry touch so the
/// TTL needs no sweeper task. A record with an operation in flight is
/// never purged: dropping it would abandon the running hatch (its
/// cancel handle gone, its drafts resurrectable) — it expires on the
/// next touch after the operation releases it.
fn pet_gen_purge(records: &mut HashMap<String, PetGenRecord>) {
    records.retain(|_, record| record.in_flight || record.created_at.elapsed() <= PET_GEN_TTL);
}

/// Insert a fresh record, evicting the oldest idle record (and
/// cancelling it) when the registry is at its cap. In-flight records
/// are never evicted; when every record is in flight the registry
/// temporarily exceeds the cap instead.
fn pet_gen_insert(records: &mut HashMap<String, PetGenRecord>, token: String, record: PetGenRecord) {
    pet_gen_purge(records);
    if records.len() >= MAX_PET_GEN_TOKENS {
        if let Some(oldest) = records
            .iter()
            .filter(|(_, record)| !record.in_flight)
            .min_by_key(|(_, record)| record.created_at)
            .map(|(key, record)| (key.clone(), record.cancel.clone()))
        {
            records.remove(&oldest.0);
            oldest.1.cancel();
        }
    }
    records.insert(token, record);
}

/// Validate a style name against the engine's supported set. The error
/// lists the accepted values and never echoes the caller's input.
fn gen_style(params: &Value) -> Result<String, RpcError> {
    let style = optional_string(params, "style")?
        .map(str::trim)
        .filter(|style| !style.is_empty())
        .unwrap_or("auto");
    if mercury_engine::petgen::STYLES.contains(&style) {
        Ok(style.to_owned())
    } else {
        Err(RpcError::invalid(format!(
            "style must be one of: {}",
            mercury_engine::petgen::STYLES.join(", ")
        )))
    }
}

/// Validate the optional provider request. Mercury resolves generation
/// through the active provider (or the Portal sign-in when the active
/// provider is a keyless Portal one), exactly like `image.generate`;
/// the requested name is recorded with the token but cannot select a
/// second configured provider, because none exists here.
fn gen_provider(params: &Value) -> Result<Option<String>, RpcError> {
    match optional_string(params, "provider")? {
        None => Ok(None),
        Some(provider) => {
            let provider = provider.trim();
            if provider.is_empty() {
                Ok(None)
            } else if provider.len() > 128 {
                Err(RpcError::invalid("provider is too long"))
            } else {
                Ok(Some(provider.to_owned()))
            }
        }
    }
}

/// Decode a `data:image/png;base64,` reference image under a hard
/// size cap. Only PNG data URLs are accepted: the engine substrate
/// attaches the reference as `data:image/png`, so any other media
/// type would be mislabeled. Errors are fixed text.
fn gen_reference(params: &Value) -> Result<Option<Vec<u8>>, RpcError> {
    let Some(raw) = optional_string(params, "referenceImage")? else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let invalid = || RpcError::invalid("referenceImage must be a base64 PNG data URL");
    let encoded = raw
        .strip_prefix("data:image/png;base64,")
        .ok_or_else(invalid)?;
    let encoded = encoded.trim();
    if encoded.is_empty() || encoded.len() > PET_REFERENCE_MAX_BYTES * 4 / 3 + 16 {
        return Err(invalid());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| invalid())?;
    if bytes.is_empty() || bytes.len() > PET_REFERENCE_MAX_BYTES || sniff_profile_asset(&bytes) != Some("png") {
        return Err(invalid());
    }
    Ok(Some(bytes))
}

/// The draft count: an integer in `1..=PET_GEN_MAX_COUNT`, default 4.
fn gen_count(params: &Value) -> Result<usize, RpcError> {
    match params.get("count") {
        None | Some(Value::Null) => Ok(4),
        Some(value) => match value.as_u64().filter(|n| *n >= 1 && *n <= PET_GEN_MAX_COUNT as u64) {
            Some(n) => Ok(n as usize),
            None => Err(RpcError::invalid("count must be an integer between 1 and 6")),
        },
    }
}

/// The pet slug for a hatch display name: lowercase ASCII words joined
/// by `-`, capped, with a `pet` fallback (the desktop appends a random
/// suffix instead; a deterministic slug keeps the contract's returned
/// slug predictable from the name).
fn gen_slug(name: &str) -> String {
    let joined = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>();
    let slug = joined
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug.chars().take(40).collect();
    let slug = slug.trim_matches('-').to_owned();
    if slug_valid(&slug) { slug } else { "pet".to_owned() }
}

impl Shared {
    /// Resolve this attempt's image endpoint the way `image.generate`
    /// does: a Portal provider with its own key is used as-is, a
    /// keyless Portal provider resolves through the sign-in, and any
    /// other configured provider is called with its own model. All
    /// failures answer fixed text; no provider detail reaches the
    /// caller.
    async fn resolve_pet_image(&self) -> Result<(Config, String), RpcError> {
        let provider = lock(&self.provider).config.clone();
        let portal_provider = mercury_engine::portal::is_portal(&provider.base_url);
        if portal_provider {
            if let Some(config) = configured_portal_image_config(&provider, true) {
                let model = config.model.clone();
                return Ok((config, model));
            }
            return mercury_engine::petgen::portal_config()
                .await
                .map(|config| {
                    let model = config.model.clone();
                    (config, model)
                })
                .map_err(|_| gen_internal("Sign in to Nous Portal (Settings › Accounts) to generate pets."));
        }
        let configured = !provider.base_url.trim().is_empty()
            && !provider.model.trim().is_empty()
            && !provider.api_key.trim().is_empty();
        if !configured {
            return Err(gen_internal("No image provider is configured for pet generation."));
        }
        let model = provider.model.clone();
        Ok((provider, model))
    }

    /// `pet.generate`: draw candidate base looks for a new pet. A
    /// prompt or a reference image is required and validated — with
    /// the style, count, and reference bytes — before any network
    /// call (missing both answers the contract's 4004). The drafts
    /// are parked under the returned token with their concept, style,
    /// and provider resolution for `pet.hatch`. Private local client
    /// only (the PRIVATE gate in `profile_method`): generation spends
    /// the account's credits.
    pub(super) async fn pet_generate(&self, params: &Value) -> RpcResult {
        gen_reject_unknown(params, &["profile", "prompt", "referenceImage", "count", "style", "provider"])?;
        let _profile = optional_string(params, "profile")?;
        let prompt = optional_string(params, "prompt")?.map(str::trim).unwrap_or_default();
        if prompt.len() > PET_GEN_MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("prompt is too long"));
        }
        let reference_raw = optional_string(params, "referenceImage")?;
        let has_reference = reference_raw.is_some_and(|raw| !raw.trim().is_empty());
        if prompt.is_empty() && !has_reference {
            return Err(RpcError::new(
                4004,
                "not_found",
                "pet.generate needs a prompt or a referenceImage",
            ));
        }
        let style = gen_style(params)?;
        let count = gen_count(params)?;
        let provider_requested = gen_provider(params)?;
        let reference = gen_reference(params)?;
        let (config, model) = self.resolve_pet_image().await?;
        let concept = prompt.to_owned();
        let token = new_id();
        let cancel = CancellationToken::new();
        {
            let mut records = self.pet_gen.lock().await;
            pet_gen_insert(
                &mut records,
                token.clone(),
                PetGenRecord {
                    drafts: Vec::new(),
                    concept: concept.clone(),
                    style: style.clone(),
                    provider: provider_requested.clone(),
                    config: config.clone(),
                    model: model.clone(),
                    created_at: Instant::now(),
                    cancel: cancel.clone(),
                    hatch_cancel_token: None,
                    in_flight: true,
                    hatch_owner: 0,
                },
            );
        }
        let drawn = mercury_engine::petgen::drafts_cancelable(
            &config,
            &model,
            &concept,
            &style,
            count,
            reference.as_deref(),
            &cancel,
        )
        .await;
        let drafts = match drawn {
            Ok(drafts) => drafts,
            Err(error) => {
                self.pet_gen.lock().await.remove(&token);
                if cancel.is_cancelled()
                    || error.to_string() == mercury_engine::petgen::CANCELLED_MESSAGE
                {
                    return Err(gen_cancelled());
                }
                return Err(gen_internal("The image provider failed to generate pet drafts."));
            }
        };
        {
            let mut records = self.pet_gen.lock().await;
            match records.get_mut(&token) {
                Some(record) => {
                    record.drafts = drafts.clone();
                    record.in_flight = false;
                }
                None => pet_gen_insert(
                    &mut records,
                    token.clone(),
                    PetGenRecord {
                        drafts: drafts.clone(),
                        concept: concept.clone(),
                        style: style.clone(),
                        provider: provider_requested,
                        config,
                        model,
                        created_at: Instant::now(),
                        cancel: cancel.clone(),
                        hatch_cancel_token: None,
                        in_flight: false,
                        hatch_owner: 0,
                    },
                ),
            }
        }
        let drafts = drafts
            .iter()
            .enumerate()
            .map(|(index, png)| {
                json!({
                    "index": index,
                    "dataUri": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)),
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({"ok": true, "token": token, "drafts": drafts}))
    }

    /// Release a hatch's claim on its record — clear the in-flight
    /// mark, the cancel alias, and the fenced handle — but only when
    /// this hatch still owns the claim, so an exit path can never
    /// unfence a successor's live handle.
    async fn pet_hatch_release(&self, token: &str, owner: u64) {
        let mut records = self.pet_gen.lock().await;
        if let Some(record) = records.get_mut(token) {
            if record.hatch_owner == owner {
                record.in_flight = false;
                record.hatch_owner = 0;
                record.cancel = CancellationToken::new();
                record.hatch_cancel_token = None;
            }
        }
    }

    /// `pet.hatch`: turn the draft picked by `index` (default 0) under
    /// `token` into a full sheet and install it under the profile pets
    /// directory — staged beside the target and renamed into place only
    /// when complete, like `pet.select` — WITHOUT setting it active
    /// (the contract: `pet.select` adopts, `pet.remove` discards). The
    /// token is consumed only after the install lands, so a failed
    /// hatch (provider error, cancellation, install failure) leaves
    /// every draft hatchable again and touches no directory and no
    /// active-pet record. An explicit `prompt`/`style` overrides the
    /// stored concept/style; an explicit `provider` re-resolves the
    /// endpoint, otherwise the generate-time resolution is reused.
    /// `cancelToken`, when given, is a caller-chosen alias `pet.cancel`
    /// can fence this hatch with.
    pub(super) async fn pet_hatch(&self, params: &Value) -> RpcResult {
        gen_reject_unknown(
            params,
            &["profile", "token", "name", "cancelToken", "index", "description", "prompt", "style", "provider"],
        )?;
        let _profile = optional_string(params, "profile")?;
        let token = required_string(params, "token")?.trim().to_owned();
        if token.is_empty() {
            return Err(RpcError::invalid("token is required"));
        }
        let name = required_string(params, "name")?.trim().to_owned();
        if name.is_empty() {
            return Err(RpcError::invalid("name is required"));
        }
        if name.len() > 200 {
            return Err(RpcError::invalid("name is too long"));
        }
        let cancel_token = match optional_string(params, "cancelToken")? {
            Some(value) if !value.trim().is_empty() && value.trim().len() <= 128 => {
                Some(value.trim().to_owned())
            }
            Some(_) => return Err(RpcError::invalid("cancelToken is too long")),
            None => None,
        };
        // An explicit style overrides the stored one; absent (or
        // empty) keeps the generate-time style. `gen_style` supplies
        // the validation and its fixed error text.
        let style_param = optional_string(params, "style")?
            .map(str::trim)
            .filter(|style| !style.is_empty())
            .map(str::to_owned);
        if style_param.is_some() {
            gen_style(params)?;
        }
        let prompt_override = optional_string(params, "prompt")?.map(str::trim).unwrap_or_default();
        if prompt_override.len() > PET_GEN_MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("prompt is too long"));
        }
        let description = optional_string(params, "description")?.map(str::trim).unwrap_or_default();
        if description.len() > 1024 {
            return Err(RpcError::invalid("description is too long"));
        }
        let provider_requested = gen_provider(params)?;
        let index = match params.get("index") {
            None | Some(Value::Null) => 0usize,
            Some(value) => value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("index must be a non-negative integer"))?,
        };

        // Claim the record atomically under the registry lock: refuse
        // a second hatch while one is in flight (or still generating),
        // and refuse a cancel alias already bound to another record's
        // live hatch, so `pet.cancel` never fences an arbitrary match.
        // The working set is taken without holding the lock across the
        // network call; `hatch_owner` lets every exit path release
        // only its own claim.
        let hatch_cancel = CancellationToken::new();
        let hatch_owner = HATCH_OWNER_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (base_png, stored_concept, stored_style, stored_provider, stored_config, stored_model) = {
            let mut records = self.pet_gen.lock().await;
            pet_gen_purge(&mut records);
            {
                let Some(record) = records.get(&token) else {
                    return Err(RpcError::new(
                        4004,
                        "not_found",
                        "No pet generation is waiting under this token",
                    ));
                };
                if record.drafts.is_empty() {
                    return Err(RpcError::invalid("pet.generate has not finished for this token"));
                }
                if record.in_flight {
                    return Err(gen_conflict("A hatch is already running for this token"));
                }
                if record.drafts.get(index).is_none() {
                    return Err(RpcError::invalid("index is out of range for this token's drafts"));
                }
                if let Some(alias) = &cancel_token {
                    let bound = records.iter().any(|(other, other_record)| {
                        other != &token && other_record.hatch_cancel_token.as_ref() == Some(alias)
                    });
                    if bound {
                        return Err(gen_conflict("This cancelToken is already bound to a running hatch"));
                    }
                }
            }
            let record = records.get_mut(&token).expect("checked above under the same lock");
            let base = record.drafts[index].clone();
            record.in_flight = true;
            record.hatch_owner = hatch_owner;
            record.cancel = hatch_cancel.clone();
            record.hatch_cancel_token = cancel_token.clone();
            (
                base,
                record.concept.clone(),
                record.style.clone(),
                record.provider.clone(),
                record.config.clone(),
                record.model.clone(),
            )
        };
        let concept = if prompt_override.is_empty() { stored_concept } else { prompt_override.to_owned() };
        let style = style_param.unwrap_or(stored_style);
        // A provider named at either step re-resolves now; otherwise
        // the generate-time resolution the drafts were drawn with is
        // reused, so both steps speak to the same endpoint.
        let (config, model) = if provider_requested.is_some() || stored_provider.is_some() {
            match self.resolve_pet_image().await {
                Ok(resolved) => resolved,
                Err(error) => {
                    self.pet_hatch_release(&token, hatch_owner).await;
                    return Err(error);
                }
            }
        } else {
            (stored_config, stored_model)
        };
        let hatched = mercury_engine::petgen::hatch_cancelable(
            &config,
            &model,
            &base_png,
            &concept,
            &style,
            &hatch_cancel,
            |_, _| {},
        )
        .await;
        let sheet = match hatched {
            Ok(sheet) => sheet,
            Err(error) => {
                // Unfence the record so a retry starts from a live
                // handle; the token itself stays unconsumed. Only this
                // hatch's own claim is released.
                self.pet_hatch_release(&token, hatch_owner).await;
                if hatch_cancel.is_cancelled()
                    || error.to_string() == mercury_engine::petgen::CANCELLED_MESSAGE
                {
                    return Err(gen_cancelled());
                }
                return Err(gen_internal("The image provider failed to hatch this pet."));
            }
        };
        let (sheet_w, sheet_h) = sheet.dimensions();
        let sheet_png = mercury_engine::petgen::png(&sheet);
        if sheet_png.len() > PET_HATCH_BASE64_MAX_BYTES {
            self.pet_hatch_release(&token, hatch_owner).await;
            return Err(gen_internal("The hatched sprite sheet exceeds the payload limit."));
        }
        // A cancel that landed while the sheet drew must still fence
        // the install: poll immediately before the install block.
        if hatch_cancel.is_cancelled() {
            self.pet_hatch_release(&token, hatch_owner).await;
            return Err(gen_cancelled());
        }
        let slug = gen_slug(&name);
        let display_name = name.clone();
        let meta_description = if description.is_empty() { concept.clone() } else { description.to_owned() };
        let root = self.library.root().to_path_buf();
        // Never overwrite an installed pet: recheck the slug target
        // immediately before installing (the closure rechecks again
        // before its rename). The token stays hatchable under another
        // name.
        if pets_dir(&root).join(&slug).exists() {
            self.pet_hatch_release(&token, hatch_owner).await;
            return Err(gen_conflict("A pet with this name already exists"));
        }
        let install_slug = slug.clone();
        let install_name = display_name.clone();
        let staged_png = sheet_png.clone();
        let installed = blocking(move || -> anyhow::Result<()> {
            // Validate exactly like `pet.select`: decode plus frame
            // dimensions before anything is written.
            let decoded = image::load_from_memory(&staged_png)
                .map_err(|_| anyhow::anyhow!("The sprite sheet could not be read"))?;
            if decoded.width() < FRAME_W || decoded.height() < FRAME_H {
                anyhow::bail!("The sprite sheet is too small");
            }
            let pets_dir = pets_dir(&root);
            std::fs::create_dir_all(&pets_dir)?;
            let stage = tempfile::Builder::new().prefix(".hatch-").tempdir_in(&pets_dir)?;
            std::fs::write(stage.path().join("sprite.png"), &staged_png)?;
            let meta = json!({
                "id": install_slug,
                "displayName": install_name,
                "description": meta_description,
                "spritesheetPath": "sprite.png",
                "generated": true,
            });
            std::fs::write(stage.path().join("pet.json"), serde_json::to_vec_pretty(&meta)?)?;
            let target = pets_dir.join(&install_slug);
            if target.exists() {
                anyhow::bail!(PET_SLUG_EXISTS);
            }
            std::fs::rename(stage.path(), &target)?;
            Ok(())
        })
        .await;
        match installed {
            Ok(()) => {}
            Err(error) if error.message == PET_SLUG_EXISTS => {
                self.pet_hatch_release(&token, hatch_owner).await;
                return Err(gen_conflict("A pet with this name already exists"));
            }
            Err(_) => {
                self.pet_hatch_release(&token, hatch_owner).await;
                return Err(gen_internal("Could not install the hatched pet."));
            }
        }
        // The install landed: only now is the token consumed, and only
        // by the hatch that owns the claim.
        {
            let mut records = self.pet_gen.lock().await;
            if records.get(&token).is_some_and(|record| record.hatch_owner == hatch_owner) {
                records.remove(&token);
            }
        }
        let revision = revision(&sheet_png);
        let (states, counts) = frame_geometry(sheet_w, sheet_h);
        Ok(json!({
            "ok": true,
            "slug": slug,
            "displayName": display_name,
            "warnings": [],
            "pet": {
                "slug": slug,
                "displayName": display_name,
                "mime": "image/png",
                "spritesheetBase64": base64::engine::general_purpose::STANDARD.encode(&sheet_png),
                "spritesheetRevision": revision,
                "frameW": FRAME_W,
                "frameH": FRAME_H,
                "framesPerState": counts.first().copied().unwrap_or(0),
                "framesByState": states.iter().zip(&counts).map(|(s, n)| (*s, *n)).collect::<BTreeMap<_, _>>(),
                "framesByRow": counts.iter().enumerate().map(|(i, n)| (i.to_string(), *n)).collect::<BTreeMap<_, _>>(),
                "loopMs": Value::Null,
                "scale": Value::Null,
                "stateRows": states,
            },
        }))
    }

    /// `pet.cancel`: fence the in-flight generate or hatch for
    /// `token` (a generate token, or the `cancelToken` alias a live
    /// hatch registered). Idempotent by contract: unknown, expired,
    /// repeated, and missing tokens all answer `{ok: true}`.
    pub(super) async fn pet_cancel(&self, params: &Value) -> RpcResult {
        gen_reject_unknown(params, &["profile", "token"])?;
        let _profile = optional_string(params, "profile")?;
        let token = optional_string(params, "token")?.map(str::trim).filter(|t| !t.is_empty());
        if let Some(token) = token {
            let mut records = self.pet_gen.lock().await;
            pet_gen_purge(&mut records);
            let handle = records
                .get(token)
                .or_else(|| records.values().find(|record| record.hatch_cancel_token.as_deref() == Some(token)))
                .map(|record| record.cancel.clone());
            drop(records);
            if let Some(handle) = handle {
                handle.cancel();
            }
        }
        Ok(json!({"ok": true}))
    }
}

