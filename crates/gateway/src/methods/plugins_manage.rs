//! `plugins.manage`: the Plugins Hub backend over the engine's plugin store.
//!
//! The engine genuinely supports listing installed records, toggling one by
//! name (`set_enabled`), removing one (`uninstall`), writing non-secret
//! settings (`set_config`), and catalog installs through the reviewed-pin
//! flow (`review_catalog_plugin` then install, the same flow the desktop
//! Plugins page uses). Those actions run here end to end. Everything else
//! the contract names has no substrate at this revision and refuses inside
//! the result (`ok: false` plus `error`), which the result union carries:
//! custom-source installs (no identifier grammar exists to derive a catalog
//! entry from), desktop-half installs and removals (the engine only scans a
//! desktop part as text; the agent install already carries the page), a
//! moved-pin `update` (no capability-delta or scan substrate computes the
//! consent the contract gates on, so a widened pin is never applied silently;
//! automatic catalog updates still apply pins), onboarding and presence
//! (no app-state substrate), and `auto_update` (no such setting exists).
//! Unknown actions are typed-invalid instead, like `cron.manage`.
//!
//! Writes are owner-only: the dispatch gate treats every write action like
//! a `cron.manage` change (private local client), and Teams classification
//! keeps members out entirely. The gate, the classifier, and this handler
//! all read `action` through the same Unicode trim, so a padded action
//! (`" toggle "`) is a write everywhere, never a read that executes.
//! Read actions (`list`, `inspect`) follow `plugins.list`'s discover
//! treatment. `restart_required` is false on toggle (this gateway
//! reconciles its plugin runtime on read, so a toggle is live without a
//! restart) and true on an install whose plugin carries a desktop half
//! the running desktop must pick up. No activation split is claimed.
//!
//! Consent params, as enforced here: `accept_capabilities`, when present,
//! must be `true` and must name the inspected pin (`ref` or
//! `inspected_sha` equalling the catalog pin the install will use) —
//! consent without the pin it consents to, or a present-but-false value,
//! refuses in the result instead of installing. `force: false` refuses to
//! overwrite an existing same-source install. Absent params keep the
//! plain flow (a supplied pin still must match). `inspect` installs
//! nothing, so it only type-checks both params. A moved-pin `update`
//! refuses regardless: no capability-delta substrate exists to consent
//! to, so `accept_capabilities` cannot honestly unlock it.
//!
//! `settings` is a patch over the saved config, applied by the engine's
//! sealed-level merge (`merge_config`): supplied non-secret values
//! overlay the saved map and secret entries survive untouched (never
//! decrypted into this path). It requires an installed plugin, refuses
//! keys the plugin schema does not declare, and refuses secret keys
//! (matched trimmed and case-insensitively). `remove` reports
//! `cleared_memory_provider` truthfully: engine uninstall only advances
//! the memory-provider revision, so the report is true only when the
//! saved selection no longer names the removed plugin afterwards.
//! `update_all` applies only the engine's pending-checked pin moves
//! (same routing as the automatic daily run) and surfaces the last
//! catalog refresh's `catalog_error`/`checked_at`; when the catalog is
//! unavailable it applies nothing and answers `ok: false`. Engine
//! failures reach callers as static messages, never with filesystem or
//! git-stderr detail.
use super::*;

const PLUGINS_MANAGE_KEYS: &[&str] = &[
    "profile", "action", "key", "name", "enable", "identifier", "repo",
    "catalog_name", "force", "ref", "inspected_sha", "accept_capabilities",
    "values", "names",
];

fn plugins_manage_bool(params: &Value, field: &str) -> std::result::Result<Option<bool>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(RpcError::invalid(format!("{field} must be a boolean"))),
    }
}

/// The plugin a `key`/`name` pair names, trimmed; `key` wins.
fn plugins_manage_plugin(params: &Value) -> std::result::Result<String, RpcError> {
    let named = optional_string(params, "key")?.or(optional_string(params, "name")?);
    let named = named.map(str::trim).filter(|name| !name.is_empty()).ok_or_else(|| {
        RpcError::invalid("key or name is required")
    })?;
    Ok(named.to_owned())
}

/// A per-action refusal in the result union (`ok: false` plus `error`).
fn plugins_manage_refused(error: impl Into<String>) -> RpcResult {
    Ok(json!({"ok": false, "error": error.into()}))
}

/// The caller-safe form of an engine failure: a static message, never
/// filesystem paths, git stderr, or temp paths from anyhow chains. Only
/// the engine's own path-free shapes pass through (schema field errors
/// and this handler's settings refusals, first line, capped); everything
/// else collapses to a fixed string per known shape.
fn plugins_manage_safe_text(text: &str) -> String {
    if text.contains("not installed") {
        return "That plugin is not installed".into();
    }
    if text.contains("plugin name is not valid") {
        return "That plugin name is not valid".into();
    }
    if text.contains("source changed") {
        return "The plugin source changed; uninstall and reinstall to use it".into();
    }
    for needle in [": expected ", "is a secret setting", "Unknown setting"] {
        if let Some(line) = text.lines().find(|line| line.contains(needle)) {
            return line.trim().chars().take(200).collect();
        }
    }
    "Plugin operation failed".into()
}

/// Engine failures are user-actionable (unknown plugin, rejected pin,
/// invalid settings), so they answer invalid rather than internal — but
/// only in their sanitized static form (`plugins_manage_safe_text`).
async fn plugins_manage_blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> std::result::Result<T, RpcError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| RpcError::internal("Plugin operation failed"))?
        .map_err(|error| RpcError::invalid(plugins_manage_safe_text(&format!("{error:#}"))))
}

fn plugins_manage_setting_type(kind: &str) -> &str {
    match kind {
        "str" => "string",
        "bool" => "boolean",
        "int" | "integer" | "float" => "number",
        other => other,
    }
}

/// One hub row from the stored record, its provenance verdict and the
/// catalog row of the same name when offered. Server rows report `unknown`:
/// servers connect per turn, so no persistent connection state exists to
/// report. Tool names are omitted for the same reason (the stored record
/// carries skills, not the live tool list).
fn plugins_manage_row(
    root: &Path,
    plugin: &plugins::Installed,
    provenance: &plugins::ProvenanceStatus,
    catalog: Option<&plugins::updates::Row>,
) -> Value {
    let status = if !plugin.enabled {
        "disabled"
    } else {
        match provenance.state {
            plugins::ProvenanceState::Trusted => "enabled",
            plugins::ProvenanceState::NeedsReview => "needs_review",
            plugins::ProvenanceState::Revoked => "revoked",
            plugins::ProvenanceState::Drift => "drift",
            plugins::ProvenanceState::DependenciesUnapproved => "dependencies_unapproved",
            plugins::ProvenanceState::PolicyError => "policy_error",
        }
    };
    let saved = plugins::config(root, &plugin.name);
    let secret_states = plugins::secret_states(root, &plugin.name);
    let settings_schema: Vec<Value> = plugins::config_schema(root, &plugin.name)
        .iter()
        .map(|field| {
            let mut row = json!({
                "key": field.key,
                "type": plugins_manage_setting_type(&field.kind),
                "label": field.key,
                "description": field.description,
                "required": false,
            });
            if field.secret {
                row["has_value"] = json!(secret_states.get(&field.key)
                    == Some(&plugins::SecretState::Saved));
            } else {
                if let Some(value) = saved.get(&field.key) {
                    row["value"] = value.clone();
                }
                if !field.default.is_empty() {
                    row["default"] = json!(field.default);
                }
            }
            row
        })
        .collect();
    let mut row = json!({
        "name": plugin.name,
        "key": plugin.name,
        "version": plugin.version,
        "description": plugin.description,
        "source": plugin.provenance.as_ref().map(|proof| proof.source.repository.as_str()).unwrap_or("unknown"),
        "status": status,
        "portable": plugin.servers.iter().any(|kind| kind != "python"),
        "install_dir": root.join("plugins").join(&plugin.name).display().to_string(),
        "has_desktop_half": plugins_manage_has_desktop(root, &plugin.name),
        "servers": plugin.servers.iter().map(|kind| {
            json!({"name": kind, "state": "unknown", "sentence": ""})
        }).collect::<Vec<_>>(),
        "installed_sha": plugin.sha,
        "settings_schema": settings_schema,
    });
    if let Some(proof) = &plugin.provenance {
        row["pinned_sha"] = json!(proof.source.commit);
    }
    if let Some(row_entry) = catalog {
        row["catalog_name"] = json!(row_entry.name);
        row["catalog_sha"] = json!(row_entry.entry.sha);
        row["update_available"] = json!(plugins::update_available(plugin, &row_entry.entry.sha));
    }
    row
}

fn plugins_manage_catalog_row<'a>(
    catalog: &'a [plugins::updates::Row],
    name: &str,
) -> Option<&'a plugins::updates::Row> {
    catalog.iter().find(|row| row.name == name)
}

/// Whether the installed checkout carries a desktop half (the same file
/// the hub row reports as `has_desktop_half`).
fn plugins_manage_has_desktop(root: &Path, name: &str) -> bool {
    root.join("plugins").join(name).join("desktop/plugin.js").is_file()
}

/// The catalog entry a catalog-sourced action installs or inspects. A
/// supplied `ref` or `inspected_sha` must equal the pinned commit exactly:
/// the commit `inspect` read is the only commit that may install.
/// `catalog_name` and a custom source (`identifier`/`repo`) are mutually
/// exclusive: naming both refuses instead of silently installing the
/// catalog entry.
fn plugins_manage_catalog_entry(
    params: &Value,
    catalog: &[plugins::updates::Row],
) -> std::result::Result<std::result::Result<plugins::CatalogEntry, String>, RpcError> {
    let custom = ["identifier", "repo"].iter().any(|field| {
        optional_string(params, field).ok().flatten().is_some_and(|value| !value.trim().is_empty())
    });
    let Some(catalog_name) = optional_string(params, "catalog_name")?
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        if !custom {
            return Err(RpcError::invalid("catalog_name is required"));
        }
        return Ok(Err(
            "Custom-source installs are not supported; install by catalog_name".into(),
        ));
    };
    if custom {
        return Ok(Err(
            "Supply either catalog_name or a custom source (identifier or repo), not both".into(),
        ));
    }
    let Some(row) = plugins_manage_catalog_row(catalog, catalog_name) else {
        return Ok(Err(format!("No catalog plugin named {catalog_name}")));
    };
    let entry = row.entry.clone();
    for field in ["ref", "inspected_sha"] {
        if let Some(wanted) = optional_string(params, field)?
            && wanted != entry.sha
        {
            return Ok(Err(format!(
                "The catalog pin {} no longer matches the inspected commit {wanted}; inspect again before installing",
                entry.sha
            )));
        }
    }
    Ok(Ok(entry))
}

impl Shared {
    pub(super) async fn rpc_plugins_manage(&self, params: &Value) -> RpcResult {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        if let Some(key) = object.keys().find(|key| !PLUGINS_MANAGE_KEYS.contains(&key.as_str())) {
            return Err(RpcError::invalid(format!("Unknown plugins.manage parameter {key}")));
        }
        let _profile = optional_string(params, "profile")?;
        let action = optional_string(params, "action")?
            .map(str::trim)
            .filter(|action| !action.is_empty())
            .unwrap_or("list")
            .to_owned();
        let root = self.library.root().to_path_buf();
        match action.as_str() {
            "list" => {
                let rows = plugins_manage_blocking({
                    let root = root.clone();
                    move || -> anyhow::Result<Value> {
                        let catalog = plugins::updates::catalog(&root);
                        let records = plugin_records(&root)?;
                        let listed: Vec<Value> = records
                            .iter()
                            .map(|(plugin, provenance)| {
                                plugins_manage_row(
                                    &root,
                                    plugin,
                                    provenance,
                                    plugins_manage_catalog_row(&catalog, &plugin.name),
                                )
                            })
                            .collect();
                        Ok(json!({
                            "plugins": listed,
                            "user_count": records.len(),
                            "bundled_count": 0,
                        }))
                    }
                })
                .await?;
                Ok(rows)
            }
            "toggle" => {
                let name = plugins_manage_plugin(params)?;
                let enable = plugins_manage_bool(params, "enable")?
                    .ok_or_else(|| RpcError::invalid("enable is required"))?;
                let toggled = plugins_manage_blocking({
                    let root = root.clone();
                    move || -> anyhow::Result<Value> {
                        let before = plugins::installed(&root)?
                            .into_iter()
                            .find(|plugin| plugin.name == name)
                            .map(|plugin| plugin.enabled);
                        plugins::set_enabled(&root, &name, enable)?;
                        let catalog = plugins::updates::catalog(&root);
                        let record = plugins::installed(&root)?
                            .into_iter()
                            .find(|plugin| plugin.name == name)
                            .ok_or_else(|| anyhow::anyhow!("That plugin is not installed"))?;
                        let provenance = plugins::provenance_status(&root, &record);
                        let row = plugins_manage_row(
                            &root,
                            &record,
                            &provenance,
                            plugins_manage_catalog_row(&catalog, &name),
                        );
                        Ok(json!({
                            "ok": true,
                            "unchanged": before == Some(enable),
                            "restart_required": false,
                            "name": name,
                            "enabled": record.enabled,
                            "plugin": row,
                        }))
                    }
                })
                .await?;
                Ok(toggled)
            }
            "remove" => {
                let name = plugins_manage_plugin(params)?;
                let removed = plugins_manage_blocking({
                    let root = root.clone();
                    move || -> anyhow::Result<Value> {
                        // Engine uninstall only advances the
                        // memory-provider revision; it does not clear a
                        // saved `Plugin(name)` selection. Report cleared
                        // only when the selection afterwards no longer
                        // names this plugin, never from intent alone.
                        let selected = |root: &Path| {
                            ProfileSettings::load(root).map(|settings| {
                                settings.memory_provider
                                    == mercury_engine::settings::MemoryProvider::Plugin(name.clone())
                            })
                        };
                        let was_selected = selected(&root)?;
                        plugins::uninstall(&root, &name)?;
                        let cleared = was_selected && !selected(&root)?;
                        Ok(json!({
                            "ok": true,
                            "name": name,
                            "cleared_memory_provider": cleared,
                        }))
                    }
                })
                .await?;
                Ok(removed)
            }
            "inspect" => {
                // Inspect installs nothing, so the consent params carry
                // no decision here — but they must still be booleans when
                // supplied, exactly as on install.
                let _force = plugins_manage_bool(params, "force")?;
                let _accept = plugins_manage_bool(params, "accept_capabilities")?;
                let catalog = plugins::updates::catalog(&root);
                let entry = match plugins_manage_catalog_entry(params, &catalog)? {
                    Ok(entry) => entry,
                    Err(error) => return plugins_manage_refused(error),
                };
                let inspected = plugins_manage_blocking({
                    let root = root.clone();
                    move || -> anyhow::Result<Value> {
                        let reviewed = plugins::review_catalog_plugin(&root, &entry)?;
                        let mut result = json!({
                            "ok": true,
                            "sha": entry.sha,
                            "insecure": false,
                            "agent_name": entry.name,
                        });
                        if let Some(areas) = &reviewed.unavailable_desktop_areas {
                            result["warnings"] = json!([areas]);
                        }
                        Ok(result)
                    }
                })
                .await?;
                Ok(inspected)
            }
            "install" => {
                let force = plugins_manage_bool(params, "force")?;
                let accept = plugins_manage_bool(params, "accept_capabilities")?;
                let enable = plugins_manage_bool(params, "enable")?;
                let catalog = plugins::updates::catalog(&root);
                let entry = match plugins_manage_catalog_entry(params, &catalog)? {
                    Ok(entry) => entry,
                    Err(error) => return plugins_manage_refused(error),
                };
                // Consent honesty: a present `accept_capabilities` must
                // be true and must name the inspected pin (the catalog
                // helper above has already refused a pin that moved);
                // consent with no pin installs nothing.
                if accept == Some(false) {
                    return plugins_manage_refused(
                        "accept_capabilities is false: consent to install was not given; inspect the plugin and accept its capabilities explicitly to proceed",
                    );
                }
                let names_pin = optional_string(params, "ref")?.is_some()
                    || optional_string(params, "inspected_sha")?.is_some();
                if accept == Some(true) && !names_pin {
                    return plugins_manage_refused(
                        "accept_capabilities requires the inspected pin: supply ref or inspected_sha from inspect so consent binds to the exact commit that installs",
                    );
                }
                let installed = plugins_manage_blocking({
                    let root = root.clone();
                    move || -> anyhow::Result<Value> {
                        // `force: false` refuses to overwrite an existing
                        // same-source install (same repository and
                        // subdir as the catalog pin; a different source
                        // keeps the reviewed flow's own refusal).
                        if force == Some(false)
                            && let Some(existing) = plugins::installed(&root)?
                                .into_iter()
                                .find(|plugin| plugin.name == entry.name)
                        {
                            let pin = plugins::PluginSource::from_catalog(&entry)?;
                            let same_source = existing.provenance.as_ref().is_none_or(|proof| {
                                proof.source.repository == pin.repository
                                    && proof.source.subdir == pin.subdir
                            });
                            if same_source {
                                return Ok(json!({
                                    "ok": false,
                                    "error": format!("{} is already installed from this source; remove it first or install with force", entry.name),
                                }));
                            }
                        }
                        let reviewed = plugins::review_catalog_plugin(&root, &entry)?;
                        let warnings = reviewed.unavailable_desktop_areas.clone();
                        let mut record = reviewed.install(&root)?;
                        if let Some(on) = enable
                            && record.enabled != on
                        {
                            plugins::set_enabled(&root, &record.name, on)?;
                            record = plugins::installed(&root)?
                                .into_iter()
                                .find(|plugin| plugin.name == record.name)
                                .ok_or_else(|| anyhow::anyhow!("That plugin is not installed"))?;
                        }
                        let missing_env: Vec<String> = plugins::secret_states(&root, &record.name)
                            .into_iter()
                            .filter(|(_, state)| *state == plugins::SecretState::Unset)
                            .map(|(key, _)| key)
                            .collect();
                        // A desktop half is picked up by the running
                        // desktop surface, so installing one reports the
                        // restart it actually needs; agent-only installs
                        // reconcile on read and need none.
                        let restart_required = plugins_manage_has_desktop(&root, &record.name);
                        let mut result = json!({
                            "ok": true,
                            "plugin_name": record.name,
                            "name": record.name,
                            "sha": record.sha,
                            "enabled": record.enabled,
                            "restart_required": restart_required,
                            "missing_env": missing_env,
                            "python_dependencies": record.provenance.as_ref()
                                .map(|proof| proof.python_requirements.clone())
                                .unwrap_or_default(),
                        });
                        if let Some(areas) = warnings {
                            result["warnings"] = json!([areas]);
                        }
                        Ok(result)
                    }
                })
                .await?;
                Ok(installed)
            }
            "install_desktop" => {
                let _force = plugins_manage_bool(params, "force")?;
                plugins_manage_refused(
                    "Desktop-half installs are not supported; the agent install carries the desktop page this gateway can show",
                )
            }
            "remove_desktop" => {
                let _name = plugins_manage_plugin(params)?;
                let _force = plugins_manage_bool(params, "force")?;
                plugins_manage_refused(
                    "Removing a desktop half alone is not supported; remove the plugin or toggle it instead",
                )
            }
            "update" => {
                let name = plugins_manage_plugin(params)?;
                // Type-checked for shape honesty, but neither param can
                // unlock a moved pin: there is no capability-delta
                // substrate to consent to (see the module docs).
                let _accept = plugins_manage_bool(params, "accept_capabilities")?;
                let _force = plugins_manage_bool(params, "force")?;
                let root_for_update = root.clone();
                let outcome = plugins_manage_blocking(move || -> anyhow::Result<Value> {
                    let record = plugins::installed(&root_for_update)?
                        .into_iter()
                        .find(|plugin| plugin.name == name)
                        .ok_or_else(|| anyhow::anyhow!("That plugin is not installed"))?;
                    let catalog = plugins::updates::catalog(&root_for_update);
                    let Some(row) = plugins_manage_catalog_row(&catalog, &name) else {
                        return Ok(json!({
                            "ok": false,
                            "error": format!("{name} is no longer offered by the plugin catalog"),
                        }));
                    };
                    if record.sha.eq_ignore_ascii_case(&row.entry.sha) {
                        return Ok(json!({
                            "ok": true,
                            "unchanged": true,
                            "name": name,
                            "sha": record.sha,
                        }));
                    }
                    Ok(json!({
                        "ok": false,
                        "error": "A moved catalog pin cannot be applied here: no capability-delta consent check exists, so the update is refused instead of applied silently; automatic catalog updates still apply pins",
                    }))
                })
                .await?;
                Ok(outcome)
            }
            "settings" => {
                let name = plugins_manage_plugin(params)?;
                let values = match params.get("values") {
                    Some(Value::Object(values)) => values.clone(),
                    _ => return Err(RpcError::invalid("values must be an object")),
                };
                let saved = plugins_manage_blocking({
                    let root = root.clone();
                    move || -> anyhow::Result<Value> {
                        // A ghost name has no installed record to patch:
                        // refuse instead of writing config for a plugin
                        // that is not installed.
                        if !plugins::installed(&root)?.iter().any(|plugin| plugin.name == name) {
                            anyhow::bail!("That plugin is not installed");
                        }
                        let schema = plugins::config_schema(&root, &name);
                        // Keys are matched trimmed; secret names also
                        // case-insensitively, so padding or casing a
                        // secret key cannot smuggle it past the refusal.
                        let mut normalized = serde_json::Map::new();
                        for (key, value) in &values {
                            normalized.insert(key.trim().to_owned(), value.clone());
                        }
                        let secret_names: Vec<String> = schema
                            .iter()
                            .filter(|field| field.secret)
                            .map(|field| field.key.trim().to_lowercase())
                            .collect();
                        for key in normalized.keys() {
                            if secret_names.contains(&key.to_lowercase()) {
                                anyhow::bail!("{key} is a secret setting; settings accepts non-secret keys only");
                            }
                            if !schema.iter().any(|field| field.key == *key) {
                                anyhow::bail!("Unknown setting {key} for {name}");
                            }
                        }
                        let validated = plugins::validate_config(&schema, &normalized)?;
                        let mut written: Vec<String> = validated.keys().cloned().collect();
                        written.sort();
                        // Sealed-level merge: validated non-secret values
                        // overlay the saved config; saved secrets stay
                        // sealed-present instead of being wiped by this
                        // patch (the old full-map `set_config` deleted
                        // every secret the caller did not re-supply).
                        plugins::merge_config(&root, &name, &validated, None)?;
                        Ok(json!({"ok": true, "name": name, "written": written}))
                    }
                })
                .await?;
                Ok(saved)
            }
            "onboarding" => plugins_manage_refused(
                "The onboarding catalog has no substrate here; no app-state check exists to answer with",
            ),
            "presence" => plugins_manage_refused(
                "Catalog presence has no substrate here; no app-state check exists to answer with",
            ),
            "update_all" => {
                let updated = plugins_manage_blocking(move || -> anyhow::Result<Value> {
                    let status = plugins::updates::status(&root);
                    let catalog = plugins::updates::catalog(&root);
                    let records = plugins::installed(&root)?;
                    let mut skipped: Vec<Value> = Vec::new();
                    let mut current = 0usize;
                    for record in &records {
                        let Some(row) = plugins_manage_catalog_row(&catalog, &record.name) else {
                            let reason = status
                                .withdrawn
                                .iter()
                                .find(|gone| gone.name == record.name)
                                .map(|gone| {
                                    if gone.reason.is_empty() {
                                        "No longer offered by the plugin catalog".to_owned()
                                    } else {
                                        gone.reason.clone()
                                    }
                                })
                                .unwrap_or_else(|| "No longer offered by the plugin catalog".into());
                            skipped.push(json!({"name": record.name, "reason": reason}));
                            continue;
                        };
                        if record.sha.eq_ignore_ascii_case(&row.entry.sha) {
                            current += 1;
                        }
                    }
                    // The catalog is unavailable when the last refresh
                    // recorded an error (or no rows survive at all):
                    // apply nothing — stale pins must not move plugins —
                    // and say so in the result instead of reporting ok.
                    let catalog_error = status.catalog_error.clone().or_else(|| {
                        catalog.is_empty().then_some("Plugin catalog is unavailable".to_owned())
                    });
                    let checked_at = status.checked_at;
                    if catalog_error.is_some() {
                        return Ok(json!({
                            "ok": false,
                            "catalog_error": catalog_error,
                            "checked_at": checked_at,
                            "results": [],
                            "skipped": skipped,
                            "current": current,
                        }));
                    }
                    // Only engine-pending pin moves apply, each checked
                    // against the recorded provenance — never a raw
                    // catalog install that bypasses that consent routing.
                    let outcomes = plugins::updates::apply_pending_updates(&root, &catalog)?;
                    let mut results: Vec<Value> = Vec::new();
                    let mut settled: Vec<String> = Vec::new();
                    for outcome in &outcomes {
                        match outcome {
                            plugins::updates::Outcome::Updated { name, from, to } => {
                                settled.push(name.clone());
                                results.push(json!({
                                    "name": name,
                                    "status": "updated",
                                    "detail": format!("{from} -> {to}"),
                                }));
                            }
                            plugins::updates::Outcome::Failed { name, error } => {
                                settled.push(name.clone());
                                results.push(json!({
                                    "name": name,
                                    "status": "failed",
                                    "detail": plugins_manage_safe_text(error),
                                }));
                            }
                            plugins::updates::Outcome::Withdrawn { name, reason } => {
                                settled.push(name.clone());
                                skipped.push(json!({
                                    "name": name,
                                    "reason": if reason.is_empty() {
                                        "No longer offered by the plugin catalog".to_owned()
                                    } else {
                                        reason.clone()
                                    },
                                }));
                            }
                        }
                    }
                    // A moved pin the pending routing did not admit
                    // (no usable provenance, or the catalog pin left the
                    // recorded source) is skipped, never applied.
                    for record in &records {
                        if settled.contains(&record.name) {
                            continue;
                        }
                        let Some(row) = plugins_manage_catalog_row(&catalog, &record.name) else {
                            continue;
                        };
                        if !record.sha.eq_ignore_ascii_case(&row.entry.sha) {
                            skipped.push(json!({
                                "name": record.name,
                                "reason": "Not eligible for automatic update to the catalog pin",
                            }));
                        }
                    }
                    let any_failed = outcomes.iter().any(|outcome| {
                        matches!(outcome, plugins::updates::Outcome::Failed { .. })
                    });
                    Ok(json!({
                        "ok": !any_failed,
                        "catalog_error": Value::Null,
                        "checked_at": checked_at,
                        "results": results,
                        "skipped": skipped,
                        "current": current,
                    }))
                })
                .await?;
                Ok(updated)
            }
            "auto_update" => {
                let _enable = plugins_manage_bool(params, "enable")?;
                plugins_manage_refused(
                    "Automatic plugin updates cannot be configured here; no such setting exists",
                )
            }
            other => Err(RpcError::invalid(format!(
                "Unknown plugins.manage action: {other}"
            ))),
        }
    }
}
