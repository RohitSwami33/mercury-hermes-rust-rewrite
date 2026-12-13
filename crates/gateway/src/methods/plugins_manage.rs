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
//! keeps members out entirely. Read actions (`list`, `inspect`) follow
//! `plugins.list`'s discover treatment. `restart_required` is false on the
//! actions that report it: this gateway reconciles its plugin runtime on
//! read, so a toggle or install is live without a restart (the desktop
//! refreshes command state the same way). No activation split is claimed.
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

/// Engine failures are user-actionable (unknown plugin, rejected pin,
/// invalid settings), so they answer invalid rather than internal.
async fn plugins_manage_blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> std::result::Result<T, RpcError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| RpcError::internal("Plugin operation failed"))?
        .map_err(|error| RpcError::invalid(format!("{error:#}")))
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
        "has_desktop_half": root.join("plugins").join(&plugin.name).join("desktop/plugin.js").is_file(),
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

/// The catalog entry a catalog-sourced action installs or inspects. A
/// supplied `ref` or `inspected_sha` must equal the pinned commit exactly:
/// the commit `inspect` read is the only commit that may install.
fn plugins_manage_catalog_entry(
    params: &Value,
    catalog: &[plugins::updates::Row],
) -> std::result::Result<std::result::Result<plugins::CatalogEntry, String>, RpcError> {
    let Some(catalog_name) = optional_string(params, "catalog_name")?
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        let custom = ["identifier", "repo"].iter().any(|field| {
            optional_string(params, field).ok().flatten().is_some_and(|value| !value.trim().is_empty())
        });
        if !custom {
            return Err(RpcError::invalid("catalog_name is required"));
        }
        return Ok(Err(
            "Custom-source installs are not supported; install by catalog_name".into(),
        ));
    };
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
                        let settings = ProfileSettings::load(&root)?;
                        let cleared = settings.memory_provider
                            == mercury_engine::settings::MemoryProvider::Plugin(name.clone());
                        plugins::uninstall(&root, &name)?;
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
                let _force = plugins_manage_bool(params, "force")?;
                let _accept = plugins_manage_bool(params, "accept_capabilities")?;
                let enable = plugins_manage_bool(params, "enable")?;
                let catalog = plugins::updates::catalog(&root);
                let entry = match plugins_manage_catalog_entry(params, &catalog)? {
                    Ok(entry) => entry,
                    Err(error) => return plugins_manage_refused(error),
                };
                let installed = plugins_manage_blocking({
                    let root = root.clone();
                    move || -> anyhow::Result<Value> {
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
                        let mut result = json!({
                            "ok": true,
                            "plugin_name": record.name,
                            "name": record.name,
                            "sha": record.sha,
                            "enabled": record.enabled,
                            "restart_required": false,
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
                        let schema = plugins::config_schema(&root, &name);
                        let secrets: Vec<&str> = schema
                            .iter()
                            .filter(|field| field.secret)
                            .map(|field| field.key.as_str())
                            .collect();
                        if let Some(key) = values.keys().find(|key| secrets.contains(&key.as_str())) {
                            anyhow::bail!("{key} is a secret setting; settings accepts non-secret keys only");
                        }
                        let validated = plugins::validate_config(&schema, &values)?;
                        let mut written: Vec<String> = validated.keys().cloned().collect();
                        written.sort();
                        plugins::set_config(&root, &name, &values, None)?;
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
                    let catalog = plugins::updates::catalog(&root);
                    let withdrawn = plugins::updates::status(&root).withdrawn;
                    let records = plugins::installed(&root)?;
                    let mut results: Vec<Value> = Vec::new();
                    let mut skipped: Vec<Value> = Vec::new();
                    let mut current = 0usize;
                    for record in &records {
                        let Some(row) = plugins_manage_catalog_row(&catalog, &record.name) else {
                            let reason = withdrawn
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
                            continue;
                        }
                        match plugins::install(&root, &row.entry.clone()) {
                            Ok(next) => results.push(json!({
                                "name": record.name,
                                "status": "updated",
                                "detail": format!("{} -> {}", record.sha, next.sha),
                            })),
                            Err(error) => results.push(json!({
                                "name": record.name,
                                "status": "failed",
                                "detail": format!("{error:#}"),
                            })),
                        }
                    }
                    Ok(json!({
                        "ok": true,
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
