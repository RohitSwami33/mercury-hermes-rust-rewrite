//! Petdex pets (`pet.gallery` / `pet.select` / `pet.info`) over the engine
//! pet store (`mercury_engine::pet`): the `<profile home>/pets/` layout the
//! desktop gallery reads and writes. The gateway depends on no desktop
//! code; both surfaces share the engine store, so a pet adopted or
//! activated here is the same pet the desktop pet window renders, and
//! vice versa.
//!
//! Divergence from the published contract, stated plainly: upstream
//! records the active pet as `display.pet.*` in profile config. Mercury
//! has no such config keys — its canonical record is the `pets/active`
//! file the desktop gallery has always written, now owned by the engine
//! store. `pet.select` writes that record (atomically) instead of config
//! keys that do not exist here. `enabled` is the display's on/off truth
//! in both shapes: an active slug is recorded and its sheet is usable.
//! There is no Mercury pet scale setting, so `pet.info` answers `scale`
//! as null rather than inventing one.
use super::*;
use base64::Engine as _;
use std::collections::{BTreeMap, HashSet};

/// Largest sheet handed back base64-encoded by `pet.info`. Sheets the
/// desktop adopts can reach the engine store's 40 MiB download cap; past
/// this bound the verb refuses the payload instead of eliding bytes a
/// renderer needs (a caller holding the current revision still gets the
/// unchanged answer, which carries no bytes).
const PET_INFO_BASE64_MAX_BYTES: usize = 16 * 1024 * 1024;

fn pet_reject_unknown(params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(RpcError::invalid(format!("Unknown pet parameter {key}")));
    }
    Ok(())
}

/// The stored sheet extension for sheet bytes, sniffed from magic bytes
/// (`sniff_profile_asset`, the attachment sniffing the profile-asset
/// verbs use) rather than trusted from a URL or filename. Only the two
/// formats the pet store layout searches for are storable sheets.
pub(super) fn pet_sheet_ext(bytes: &[u8]) -> Option<&'static str> {
    match sniff_profile_asset(bytes) {
        Some("png") => Some("png"),
        Some("webp") => Some("webp"),
        _ => None,
    }
}

/// Decode-validate sheet bytes and return their dimensions. Runs on a
/// blocking thread (callers invoke it inside `blocking(...)`): image
/// decoding is CPU work that must not occupy the async runtime.
fn pet_sheet_dimensions(bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| anyhow::anyhow!("The sprite sheet could not be read"))?;
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|_| anyhow::anyhow!("The sprite sheet could not be read"))?;
    let (width, height) = (decoded.width(), decoded.height());
    if width < mercury_engine::pet::FRAME_W || height < mercury_engine::pet::FRAME_H {
        anyhow::bail!("The sprite sheet is too small");
    }
    Ok((width, height))
}

fn pet_bool(params: &Value, name: &str) -> Result<bool, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(RpcError::invalid(format!("{name} must be a boolean"))),
    }
}

fn pet_entry(
    slug: &str,
    display_name: &str,
    installed: bool,
    spritesheet_url: &str,
    curated: Option<bool>,
    generated: bool,
) -> Value {
    json!({
        "slug": slug,
        "displayName": display_name,
        "installed": installed,
        "spritesheetUrl": spritesheet_url,
        "curated": curated,
        "generated": generated,
    })
}

struct PetLocalState {
    active: String,
    enabled: bool,
    installed: Vec<mercury_engine::pet::Installed>,
}

fn pet_local_state(root: PathBuf) -> PetLocalState {
    PetLocalState {
        active: mercury_engine::pet::active_slug(&root).unwrap_or_default(),
        enabled: mercury_engine::pet::active_usable(&root),
        installed: mercury_engine::pet::installed(&root),
    }
}

fn pet_installed_entries(state: &PetLocalState) -> Vec<Value> {
    state
        .installed
        .iter()
        .map(|pet| pet_entry(&pet.slug, &pet.display_name, true, "", None, pet.generated))
        .collect()
}

impl Shared {
    /// `pet.gallery`: the petdex gallery plus local install state.
    /// `localOnly` skips the remote manifest; a failed manifest fetch
    /// falls back to installed-only, as the published summary promises
    /// ("installed-only offline"), instead of failing the picker. The
    /// pinned result shape carries no degraded marker for that fallback
    /// (its keys are exactly `enabled`/`active`/`pets`), so the
    /// installed-only answer is returned silently, as before.
    /// Installed pets the manifest does not list (locally generated
    /// ones) are appended after the manifest rows.
    pub(super) async fn pet_gallery(&self, params: &Value) -> RpcResult {
        pet_reject_unknown(params, &["profile", "localOnly"])?;
        let _profile = optional_string(params, "profile")?;
        let local_only = pet_bool(params, "localOnly")?;
        let root = self.library.root().to_path_buf();
        let state = blocking(move || Ok(pet_local_state(root))).await?;
        let pets = if local_only {
            pet_installed_entries(&state)
        } else {
            match mercury_engine::pet::fetch_manifest().await {
                Ok(manifest) => {
                    let installed: std::collections::HashMap<&str, &mercury_engine::pet::Installed> =
                        state.installed.iter().map(|p| (p.slug.as_str(), p)).collect();
                    let mut rows: Vec<Value> = manifest
                        .iter()
                        .map(|entry| {
                            let local = installed.get(entry.slug.as_str());
                            pet_entry(
                                &entry.slug,
                                &entry.display_name,
                                local.is_some(),
                                &entry.spritesheet_url,
                                entry.curated,
                                local.is_some_and(|p| p.generated),
                            )
                        })
                        .collect();
                    let listed: HashSet<&str> = manifest.iter().map(|e| e.slug.as_str()).collect();
                    for pet in &state.installed {
                        if !listed.contains(pet.slug.as_str()) {
                            rows.push(pet_entry(&pet.slug, &pet.display_name, true, "", None, pet.generated));
                        }
                    }
                    rows
                }
                Err(_) => pet_installed_entries(&state),
            }
        };
        Ok(json!({"enabled": state.enabled, "active": state.active, "pets": pets}))
    }

    /// `pet.info`: the active pet for sprite renderers — sheet bytes
    /// (base64), frame geometry, and the state-row taxonomy. With no
    /// usable active pet the answer is `{enabled: false}` and nothing
    /// else. When the caller's `knownRevision` is the sheet's current
    /// revision, the bytes are elided and `spritesheetUnchanged` is set.
    pub(super) async fn pet_info(&self, params: &Value) -> RpcResult {
        pet_reject_unknown(params, &["profile", "knownRevision"])?;
        let _profile = optional_string(params, "profile")?;
        let known = optional_string(params, "knownRevision")?
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let root = self.library.root().to_path_buf();
        let loaded = blocking(move || {
            mercury_engine::pet::load_active(&root).map_err(|e| anyhow::anyhow!(e))
        })
        .await?;
        let Some(sheet) = loaded else {
            return Ok(json!({"enabled": false}));
        };
        let revision = mercury_engine::pet::revision(&sheet.bytes);
        let unchanged = known.as_deref() == Some(revision.as_str());
        if !unchanged && sheet.bytes.len() > PET_INFO_BASE64_MAX_BYTES {
            return Err(RpcError::internal(format!(
                "The active pet's sprite sheet is {} bytes, over the {}-byte pet.info payload limit; send its current knownRevision instead",
                sheet.bytes.len(),
                PET_INFO_BASE64_MAX_BYTES
            )));
        }
        let (states, counts) = mercury_engine::pet::frame_geometry(sheet.width, sheet.height);
        // Sniffed from the sheet bytes themselves, never the filename: a
        // mislabeled or renamed file must not misreport its media type.
        let mime = match pet_sheet_ext(&sheet.bytes) {
            Some("png") => "image/png",
            Some("webp") => "image/webp",
            _ => "application/octet-stream",
        };
        let mut result = json!({
            "enabled": true,
            "slug": sheet.slug,
            "displayName": sheet.display_name,
            "mime": mime,
            "spritesheetRevision": revision,
            "spritesheetUnchanged": unchanged,
            "frameW": mercury_engine::pet::FRAME_W,
            "frameH": mercury_engine::pet::FRAME_H,
            "framesPerState": counts.first().copied().unwrap_or(0),
            "framesByState": states.iter().zip(&counts).map(|(s, n)| (*s, *n)).collect::<BTreeMap<_, _>>(),
            "framesByRow": counts.iter().enumerate().map(|(i, n)| (i.to_string(), *n)).collect::<BTreeMap<_, _>>(),
            "loopMs": Value::Null,
            "scale": Value::Null,
            "stateRows": states,
        });
        if !unchanged {
            result["spritesheetBase64"] =
                json!(base64::engine::general_purpose::STANDARD.encode(&sheet.bytes));
        }
        Ok(result)
    }

    /// `pet.select`: adopt a pet — install it from the gallery when it is
    /// not installed yet (sheet validated before anything is written),
    /// then record it active through the engine store the desktop
    /// gallery uses. The already-installed shortcut validates the sheet
    /// on disk exactly like a fresh download (decode plus frame
    /// dimensions, on a blocking thread) before activating: a corrupt
    /// or partial sheet left by an interrupted install is refused, never
    /// activated. Downloads stage into a sibling temp directory and
    /// rename into place only when complete and valid, so a failure at
    /// any point leaves no partial sheet behind to activate later; the
    /// active record is written only after the install succeeds, so a
    /// failed adopt leaves the current pet untouched, and a failed
    /// active write is reported, never answered as success.
    /// Owner-only: the PRIVATE gate in `profile_method` keeps this on
    /// the private local client, like every other profile-home write.
    pub(super) async fn pet_select(&self, params: &Value) -> RpcResult {
        pet_reject_unknown(params, &["profile", "slug"])?;
        let _profile = optional_string(params, "profile")?;
        let slug = required_string(params, "slug")?.trim().to_owned();
        if !mercury_engine::pet::slug_valid(&slug) {
            return Err(RpcError::invalid("invalid pet slug"));
        }
        let root = self.library.root().to_path_buf();

        if let Some(sheet_file) = mercury_engine::pet::sheet_path(&root, &slug) {
            let display = blocking({
                let root = root.clone();
                let slug = slug.clone();
                move || -> anyhow::Result<String> {
                    use std::io::Read as _;
                    let mut bytes = Vec::new();
                    let mut file = std::fs::File::open(&sheet_file)?;
                    std::io::Read::by_ref(&mut file)
                        .take((mercury_engine::pet::SHEET_MAX_BYTES + 1) as u64)
                        .read_to_end(&mut bytes)?;
                    if bytes.len() > mercury_engine::pet::SHEET_MAX_BYTES {
                        anyhow::bail!("The sprite sheet exceeds {} bytes", mercury_engine::pet::SHEET_MAX_BYTES);
                    }
                    pet_sheet_dimensions(&bytes)?;
                    Ok(mercury_engine::pet::installed(&root)
                        .iter()
                        .find(|p| p.slug == slug)
                        .map(|p| p.display_name.clone())
                        .unwrap_or_else(|| slug.clone()))
                }
            })
            .await?;
            let root = root.clone();
            let active = slug.clone();
            blocking(move || {
                mercury_engine::pet::set_active(&root, Some(&active))?;
                Ok::<(), anyhow::Error>(())
            })
            .await?;
            return Ok(json!({"ok": true, "slug": slug, "displayName": display}));
        }

        let manifest = mercury_engine::pet::fetch_manifest()
            .await
            .map_err(|_| RpcError::internal("Could not load the pet gallery to adopt this pet."))?;
        let Some(entry) = manifest.into_iter().find(|e| e.slug == slug) else {
            return Err(RpcError::new(
                4004,
                "not_found",
                format!("No pet named '{slug}' in the gallery or installed pets"),
            ));
        };
        let sheet = mercury_engine::pet::download(
            &entry.spritesheet_url,
            mercury_engine::pet::SHEET_MAX_BYTES,
        )
        .await
        .map_err(|_| RpcError::internal("Could not download this pet."))?;
        let meta = if entry.pet_json_url.is_empty() {
            None
        } else {
            mercury_engine::pet::download(&entry.pet_json_url, mercury_engine::pet::PET_JSON_MAX_BYTES)
                .await
                .ok()
        };
        let display = entry.display_name.clone();
        let target_slug = slug.clone();
        // Validate (decode, dimensions, sniffed format) and install on a
        // blocking thread: stage beside the target, then rename into
        // place. Any failure before the rename leaves the target exactly
        // as it was (no partial sheet, pre-existing directory included)
        // and the staged temp directory is removed with it.
        blocking(move || -> anyhow::Result<()> {
            pet_sheet_dimensions(&sheet)?;
            let ext = pet_sheet_ext(&sheet)
                .ok_or_else(|| anyhow::anyhow!("The sprite sheet could not be read"))?;
            let pets_dir = mercury_engine::pet::pets_dir(&root);
            std::fs::create_dir_all(&pets_dir)?;
            let stage = tempfile::Builder::new()
                .prefix(".adopt-")
                .tempdir_in(&pets_dir)?;
            let staged = (|| -> anyhow::Result<()> {
                std::fs::write(stage.path().join(format!("sprite.{ext}")), &sheet)?;
                if let Some(meta) = &meta {
                    std::fs::write(stage.path().join("pet.json"), meta)
                        .map_err(|_| anyhow::anyhow!("Could not save the pet's record"))?;
                }
                Ok(())
            })();
            if let Err(error) = staged {
                return Err(error);
            }
            let target = pets_dir.join(&target_slug);
            let backup = pets_dir.join(format!(".adopt-backup-{}-{target_slug}", new_id()));
            let had_target = target.exists();
            if had_target {
                std::fs::rename(&target, &backup)?;
            }
            if let Err(error) = std::fs::rename(stage.path(), &target) {
                if had_target {
                    let _ = std::fs::rename(&backup, &target);
                }
                return Err(error.into());
            }
            if had_target {
                let _ = std::fs::remove_dir_all(&backup);
            }
            mercury_engine::pet::set_active(&root, Some(&target_slug))?;
            Ok(())
        })
        .await?;
        Ok(json!({"ok": true, "slug": slug, "displayName": display}))
    }
}
