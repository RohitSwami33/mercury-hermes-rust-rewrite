//! Plugins Hub verbs: `plugins.manage`, `plugins.catalog.lookup`, and
//! `skills.manage` (the local halves). Every action maps onto the engine
//! functions the desktop already drives -- `plugins::install`,
//! `plugins::set_enabled`, `plugins::uninstall`, `plugins::installed`,
//! `plugins::provenance_status`, and the local catalog read in
//! `plugins::updates::catalog` -- never a parallel path. The catalog read
//! is local only: the cached copy under the profile, or the bundled
//! snapshot when no cache has been fetched yet; fetching is the daily
//! refresh's job (`plugins::updates::run`, driven by the desktop and by
//! `plugin_updates`), never this handler's.
//!
//! Deferred, by design of this slice: `plugins.manage` install_desktop,
//! remove_desktop, settings, onboarding, presence, update_all, and
//! auto_update; `skills.manage` search, browse, and hub install. Those
//! answer unsupported rather than guessing at a hub Mercury does not run.
//!
//! Provenance is the install gate: the engine refuses revoked sources and
//! unapproved Python dependencies inside `install`, refuses to enable a
//! plugin whose `ProvenanceState` is not `Trusted` inside `set_enabled`,
//! and this file refuses a manual update of an untrusted install before
//! it re-pins. `force` only permits replacing an installed plugin; it
//! never bypasses those policy checks.
use super::*;
use std::collections::BTreeMap;

/// The bare-name rule catalog IDs follow, mirroring the engine's
/// `plugins::valid_name` (its catalog rows are filtered by the same rule).
fn hub_catalog_name_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains("--")
        && !name.contains("..")
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b'_')
        })
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
}

/// The default `list` action and trimmed string parameters, as upstream's
/// dispatcher reads them.
fn hub_action(params: &Value, label: &str) -> std::result::Result<String, RpcError> {
    match params.get("action") {
        None | Some(Value::Null) => Ok("list".to_owned()),
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|action| !action.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::invalid(format!("{label} action must be a string"))),
    }
}

fn hub_string(
    params: &Value,
    name: &str,
) -> std::result::Result<Option<String>, RpcError> {
    Ok(optional_string(params, name)?
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned))
}

/// Engine mutations, with the engine's own message kept whole: the
/// provenance refusal reaches the client, not a bare internal error.
async fn hub_blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> std::result::Result<T, RpcError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| RpcError::internal("Plugin operation failed"))?
        .map_err(|error| RpcError::new(4021, "operation_failed", format!("{error:#}")))
}

fn hub_install_dir(root: &Path, name: &str) -> PathBuf {
    root.join("plugins").join(name)
}

/// One manifest `config_schema` field as a hub settings field. Secrets
/// carry no value, only whether one is saved, as upstream does. Saved
/// values of non-secret fields are gated to the private local peer too:
/// a canonical non-local peer keeps the schema shape, with null values.
fn hub_settings_schema(root: &Path, plugin: &plugins::Installed, private: bool) -> Vec<Value> {
    let saved = private.then(|| plugins::config(root, &plugin.name)).unwrap_or_default();
    let secrets = plugins::secret_states(root, &plugin.name);
    plugins::config_schema(root, &plugin.name)
        .into_iter()
        .map(|field| {
            let kind = if field.secret {
                "secret"
            } else {
                match field.kind.as_str() {
                    "bool" | "boolean" => "boolean",
                    "int" | "integer" | "float" | "number" => "number",
                    "list" | "array" | "dict" | "object" | "map" | "mapping" => "json",
                    "enum" => "enum",
                    _ => "string",
                }
            };
            let mut row = json!({
                "key": field.key,
                "type": kind,
                "label": field.key,
                "description": field.description,
                "required": false,
                "value": if field.secret || !private {
                    Value::Null
                } else {
                    saved.get(&field.key).cloned().unwrap_or(Value::Null)
                },
                "default": if field.default.is_empty() {
                    Value::Null
                } else {
                    json!(field.default)
                },
            });
            if field.secret {
                row["env"] = Value::Null;
                row["has_value"] = json!(secrets
                    .get(&field.key)
                    .is_some_and(|state| *state != plugins::SecretState::Unset));
            }
            row
        })
        .collect()
}

/// One installed plugin as an `AgentPluginRow`. Server rows are `unknown`:
/// Mercury connects plugin servers per turn and holds no live inventory
/// to report `connected` from.
fn hub_plugin_row(
    root: &Path,
    plugin: &plugins::Installed,
    provenance: &plugins::ProvenanceStatus,
    catalog: Option<&plugins::updates::Row>,
    private: bool,
) -> Value {
    let install_dir = hub_install_dir(root, &plugin.name);
    let trusted = provenance.state == plugins::ProvenanceState::Trusted;
    let status = if plugin.enabled && trusted {
        "enabled"
    } else if plugin.enabled {
        "not enabled"
    } else {
        "disabled"
    };
    let servers: Vec<Value> = plugin
        .servers
        .iter()
        .map(|name| json!({"name": name, "state": "unknown", "sentence": ""}))
        .collect();
    let mut row = json!({
        "name": plugin.name,
        "key": plugin.name,
        "version": plugin.version,
        "description": plugin.description,
        "source": "user",
        "status": status,
        "portable": install_dir.join("plugin.json").is_file(),
        // The host path is private-local detail, like saved config values:
        // `plugins.list` never exposed it to non-local peers.
        "install_dir": if private {
            json!(install_dir.display().to_string())
        } else {
            Value::Null
        },
        "has_desktop_half": install_dir.join("desktop/plugin.js").is_file(),
        "servers": servers,
        "settings_schema": hub_settings_schema(root, plugin, private),
        "tools": [],
    });
    if !plugin.sha.is_empty() {
        row["installed_sha"] = json!(plugin.sha);
    }
    if let Some(pin) = plugin.provenance.as_ref().filter(|pin| !pin.source.commit.is_empty()) {
        row["pinned_sha"] = json!(pin.source.commit);
    }
    if let Some(row_entry) = catalog {
        let available = plugins::update_available(plugin, &row_entry.entry.sha);
        row["catalog_name"] = json!(row_entry.entry.name);
        row["catalog_tier"] = json!("community");
        row["catalog_sha"] = json!(row_entry.entry.sha);
        row["update_available"] = json!(available);
        if available {
            row["update_target"] = json!(row_entry.entry.sha);
        }
    }
    row
}

fn hub_catalog_map(root: &Path) -> BTreeMap<String, plugins::updates::Row> {
    plugins::updates::catalog(root)
        .into_iter()
        .map(|row| (row.name.clone(), row))
        .collect()
}

fn hub_list_document(root: &Path, private: bool) -> anyhow::Result<Value> {
    let catalog = hub_catalog_map(root);
    let records = plugin_records(root)?;
    let plugins: Vec<Value> = records
        .iter()
        .map(|(plugin, provenance)| {
            hub_plugin_row(root, plugin, provenance, catalog.get(&plugin.name), private)
        })
        .collect();
    let user_count = plugins.len();
    Ok(json!({
        "plugins": plugins,
        "user_count": user_count,
        "bundled_count": 0,
    }))
}

fn hub_row_for(root: &Path, name: &str, private: bool) -> anyhow::Result<Option<Value>> {
    let catalog = hub_catalog_map(root);
    Ok(plugin_records(root)?
        .into_iter()
        .find(|(plugin, _)| plugin.name == name)
        .map(|(plugin, provenance)| {
            hub_plugin_row(root, &plugin, &provenance, catalog.get(&plugin.name), private)
        }))
}

/// The read-only update check over the local catalog only: refreshed rows
/// plus one check result per installed plugin, in upstream's check shape.
/// Nothing is fetched and nothing is installed.
fn hub_check_document(root: &Path, private: bool) -> anyhow::Result<Value> {
    let catalog = hub_catalog_map(root);
    let records = plugin_records(root)?;
    let mut rows = Vec::new();
    let mut check_results = Vec::new();
    for (plugin, provenance) in &records {
        let entry = catalog.get(&plugin.name);
        rows.push(hub_plugin_row(root, plugin, provenance, entry, private));
        let (latest, available, reason) = match (plugin.provenance.as_ref(), entry) {
            (None, _) => (None, None, "no provenance; not auto-updatable"),
            (Some(_), None) => (
                None,
                None,
                "catalog entry is unavailable; installed pin retained",
            ),
            (Some(_), Some(entry)) => {
                let available = plugins::update_available(plugin, &entry.entry.sha);
                (
                    Some(entry.entry.sha.clone()),
                    Some(available),
                    if available {
                        "update available in the local catalog"
                    } else {
                        "up to date"
                    },
                )
            }
        };
        check_results.push(json!({
            "name": plugin.name,
            "class": if plugin.provenance.is_some() { "catalog" } else { "manual" },
            "current": (!plugin.sha.is_empty()).then_some(plugin.sha.clone()),
            "latest": latest,
            "update_available": available,
            "needs_fixing": Value::Null,
            "min_hermes": Value::Null,
            "reason": reason,
        }));
    }
    Ok(json!({"check_results": check_results, "plugins": rows}))
}

/// Pre-install inspection (`inspect`): an installed plugin is described
/// from its own files and provenance; a catalog name from its local pin.
/// A source Mercury cannot read answers `ok: false` with the reason,
/// never a guess at its halves.
fn hub_inspect_document(root: &Path, target: &str, reference: Option<&str>, private: bool) -> Value {
    let records = plugin_records(root).unwrap_or_default();
    if let Some((plugin, provenance)) = records.iter().find(|(plugin, _)| plugin.name == target) {
        let install_dir = hub_install_dir(root, target);
        let agent = install_dir.join("plugin.json").is_file()
            || install_dir.join("plugin.yaml").is_file()
            || install_dir.join("__init__.py").is_file();
        let has_desktop = install_dir.join("desktop/plugin.js").is_file();
        let mut warnings: Vec<Value> = provenance
            .reason
            .iter()
            .map(|reason| json!(reason))
            .collect();
        if !agent {
            warnings.push(json!("installed plugin files are unavailable"));
        }
        let catalog = hub_catalog_map(root);
        return json!({
            "ok": true,
            "name": plugin.name,
            "plugin_name": plugin.name,
            "agent": agent,
            "desktop": has_desktop,
            "agent_name": plugin.name,
            "desktop_name": has_desktop.then_some(plugin.name.as_str()),
            "sha": plugin.sha,
            "warnings": warnings,
            "insecure": provenance.state != plugins::ProvenanceState::Trusted,
            "enabled": plugin.enabled,
            "plugin": hub_plugin_row(root, plugin, provenance, catalog.get(target), private),
        });
    }
    let catalog = hub_catalog_map(root);
    match catalog.get(target) {
        Some(entry) if reference.is_none_or(|reference| reference.eq_ignore_ascii_case(&entry.entry.sha)) => {
            json!({
                "ok": true,
                "name": entry.entry.name,
                "plugin_name": entry.entry.name,
                "agent": true,
                "desktop": false,
                "agent_name": entry.entry.name,
                "desktop_name": Value::Null,
                "sha": entry.entry.sha,
                "warnings": [],
                "insecure": false,
            })
        }
        Some(entry) => json!({
            "ok": false,
            "error": format!(
                "catalog pin for '{target}' is {}, not the inspected ref {}",
                entry.entry.sha,
                reference.unwrap_or_default()
            ),
            "name": entry.entry.name,
            "sha": entry.entry.sha,
        }),
        None => json!({
            "ok": false,
            "error": format!(
                "plugin '{target}' is not installed and is not in the local catalog"
            ),
            "name": target,
        }),
    }
}

/// The plugin name a direct repository install derives from `repo`: its
/// last path segment, with an optional `.git` suffix stripped. Both
/// `https://host/org/my-plugin` and `.../my-plugin.git` name `my-plugin`.
fn hub_repo_name(repo: &str) -> &str {
    let segment = repo.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    segment.strip_suffix(".git").unwrap_or(segment)
}

/// The exact pin an `install` installs: the local catalog entry for a
/// catalog name (or a bare identifier naming one), else the repository
/// and commit the caller pinned with `ref`. The engine's `install` is
/// the only installer either way.
fn hub_install_entry(
    root: &Path,
    identifier: Option<&str>,
    catalog_name: Option<&str>,
    reference: Option<&str>,
) -> anyhow::Result<plugins::CatalogEntry> {
    let wanted = catalog_name
        .filter(|name| hub_catalog_name_valid(name))
        .or_else(|| identifier.filter(|name| hub_catalog_name_valid(name)));
    if let Some(name) = wanted {
        let catalog = hub_catalog_map(root);
        return catalog
            .get(name)
            .map(|row| row.entry.clone())
            .ok_or_else(|| anyhow::anyhow!("plugin '{name}' is not in the local catalog"));
    }
    let repo = identifier
        .ok_or_else(|| anyhow::anyhow!("plugins.install requires a catalog name or a repository"))?;
    let sha = reference
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "plugins.install from a repository requires 'ref' as the exact 40-character commit in Mercury"
            )
        })?;
    let name = hub_repo_name(repo);
    anyhow::ensure!(
        hub_catalog_name_valid(name),
        "cannot derive a valid plugin name from repository '{repo}'"
    );
    Ok(plugins::CatalogEntry {
        name: name.to_owned(),
        title: String::new(),
        repo: repo.to_owned(),
        sha: sha.to_owned(),
        subdir: String::new(),
    })
}

fn hub_skill_info(root: &Path, id: &str) -> Value {
    let entry = skill_catalog::entries().iter().find(|entry| entry.id == id);
    let document = skill_catalog::document(root, id).ok().flatten();
    let from_document = document.as_deref().and_then(|doc| {
        doc.lines()
            .take(18)
            .find_map(|line| line.strip_prefix("description:"))
            .map(|value| value.trim().trim_matches('"').to_owned())
    });
    let description = from_document
        .filter(|value| !value.is_empty())
        .or_else(|| entry.map(|entry| entry.description.clone()))
        .unwrap_or_default();
    let slug = id.rsplit('/').next().unwrap_or(id);
    let category = id
        .strip_suffix(&format!("/{slug}"))
        .and_then(|prefix| prefix.rsplit('/').next())
        .filter(|category| !category.is_empty());
    let source = entry
        .map(|entry| entry.source.clone())
        .filter(|source| !source.is_empty())
        .unwrap_or_else(|| {
            if id.starts_with("plugin/") {
                "plugin".to_owned()
            } else if id.starts_with("NousResearch/") {
                "built-in".to_owned()
            } else {
                "local".to_owned()
            }
        });
    json!({
        "name": slug,
        "description": description,
        "source": source,
        "identifier": id,
        "tags": category.into_iter().collect::<Vec<_>>(),
        "skill_md_preview": document.map(|doc| doc.chars().take(500).collect::<String>()),
    })
}

/// `skills.manage inspect`: resolve against the installed catalog first
/// (exact id, then a unique slug), then the published local snapshot.
/// An identifier that resolves nowhere answers an empty info object.
fn hub_skill_inspect(root: &Path, query: &str) -> Value {
    let wanted = query.strip_prefix("catalog:").unwrap_or(query).trim();
    if wanted.is_empty() {
        return json!({});
    }
    let Ok(status) = skill_catalog::status(root) else {
        return json!({});
    };
    if status.installed.contains(wanted) {
        return hub_skill_info(root, wanted);
    }
    let matches: Vec<&String> = status
        .installed
        .iter()
        .filter(|id| id.rsplit('/').next() == Some(wanted))
        .collect();
    if matches.len() == 1 {
        return hub_skill_info(root, matches[0]);
    }
    if matches.len() > 1 {
        return json!({});
    }
    let entries = skill_catalog::entries();
    if let Some(entry) = entries.iter().find(|entry| entry.id == wanted) {
        return hub_skill_info(root, &entry.id);
    }
    let named: Vec<_> = entries.iter().filter(|entry| entry.name == wanted).collect();
    if named.len() == 1 {
        return hub_skill_info(root, &named[0].id);
    }
    json!({})
}

fn hub_skills_list(root: &Path) -> anyhow::Result<Value> {
    let status = skill_catalog::status(root)?;
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in status.installed.difference(&status.disabled) {
        let slug = id.rsplit('/').next().unwrap_or(id.as_str());
        let category = id
            .strip_suffix(&format!("/{slug}"))
            .and_then(|prefix| prefix.rsplit('/').next())
            .filter(|category| !category.is_empty())
            .unwrap_or("general");
        let names = grouped.entry(category.to_owned()).or_default();
        if !names.iter().any(|name| name == slug) {
            names.push(slug.to_owned());
        }
    }
    for names in grouped.values_mut() {
        names.sort();
        names.dedup();
    }
    Ok(json!({"skills": grouped}))
}

impl Shared {
    /// `plugins.manage`: the Plugins Hub dispatcher over the engine's
    /// installed-plugin functions. `list` and `check` are local reads;
    /// `toggle`, `install`, `update`, and `remove` mutate through
    /// `plugins::set_enabled`, `plugins::install`, and
    /// `plugins::uninstall`, so the provenance and policy gates inside
    /// those functions decide what is refused.
    pub(super) async fn plugins_manage(
        self: &Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let action = hub_action(params, "plugins")?;
        // Rows carry saved config values and the host install path only to
        // the private local peer; other canonical peers read the same
        // verbs with those fields nulled (see `hub_plugin_row`).
        let private = peer.local_native;
        let root = self.library.root().to_owned();
        match action.as_str() {
            "list" => blocking(move || hub_list_document(&root, private)).await,
            "check" => blocking(move || hub_check_document(&root, private)).await,
            "inspect" => {
                let target = hub_string(params, "catalog_name")?
                    .or(hub_string(params, "identifier")?)
                    .or(hub_string(params, "repo")?)
                    .or(hub_string(params, "name")?)
                    .or(hub_string(params, "key")?)
                    .ok_or_else(|| {
                        RpcError::invalid(
                            "plugins.inspect requires 'identifier', 'repo', or 'catalog_name'",
                        )
                    })?;
                let reference = hub_string(params, "ref")?;
                let root = self.library.root().to_owned();
                blocking(move || Ok(hub_inspect_document(&root, &target, reference.as_deref(), private)))
                    .await
            }
            "toggle" => {
                let ident = hub_string(params, "key")?
                    .or(hub_string(params, "name")?)
                    .ok_or_else(|| {
                        RpcError::invalid("plugins.toggle requires a 'key' or 'name'")
                    })?;
                let enable = params
                    .get("enable")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        RpcError::invalid("plugins.toggle requires a boolean 'enable'")
                    })?;
                let root = self.library.root().to_owned();
                let root_before = root.clone();
                let ident_before = ident.clone();
                let was_enabled = blocking(move || {
                    Ok(plugin_records(&root_before)?
                        .into_iter()
                        .find(|(plugin, _)| plugin.name == ident_before)
                        .map(|(plugin, _)| plugin.enabled))
                })
                .await?;
                let Some(was_enabled) = was_enabled else {
                    return Err(RpcError::new(
                        4004,
                        "not_found",
                        format!("plugin '{ident}' not found"),
                    ));
                };
                let root_toggle = root.clone();
                let ident_toggle = ident.clone();
                hub_blocking(move || {
                    plugins::set_enabled(&root_toggle, &ident_toggle, enable)
                })
                .await?;
                let ident_row = ident.clone();
                let row = blocking(move || hub_row_for(&root, &ident_row, private)).await?;
                Ok(json!({
                    "ok": true,
                    "unchanged": was_enabled == enable,
                    "restart_required": false,
                    "gateway_reloaded": false,
                    "name": ident,
                    "enabled": enable,
                    "plugin": row,
                }))
            }
            "install" => {
                let identifier = hub_string(params, "identifier")?
                    .or(hub_string(params, "repo")?);
                let catalog_name = hub_string(params, "catalog_name")?;
                if identifier.is_none() && catalog_name.is_none() {
                    return Err(RpcError::invalid(
                        "plugins.install requires 'identifier', 'repo', or 'catalog_name'",
                    ));
                }
                let force = params["force"].as_bool().unwrap_or(false);
                // Like `toggle`, a present non-boolean `enable` is invalid
                // params, never silently ignored; absent or null leaves
                // the installed state as-is.
                let enable = match params.get("enable") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_bool().ok_or_else(|| {
                        RpcError::invalid("plugins.install requires a boolean 'enable'")
                    })?),
                };
                let reference = hub_string(params, "ref")?;
                let inspected = hub_string(params, "inspected_sha")?;
                let root_entry = root.clone();
                let reference_entry = reference.clone();
                let entry = hub_blocking(move || {
                    hub_install_entry(
                        &root_entry,
                        identifier.as_deref(),
                        catalog_name.as_deref(),
                        reference_entry.as_deref(),
                    )
                })
                .await?;
                if let Some(expected) = inspected.as_deref().or(reference.as_deref())
                    && !expected.eq_ignore_ascii_case(&entry.sha)
                {
                    return Err(RpcError::new(
                        4090,
                        "source_moved",
                        format!(
                            "plugin source moved since it was inspected: expected {expected}, pin is {}",
                            entry.sha
                        ),
                    ));
                }
                let root_check = root.clone();
                let entry_name = entry.name.clone();
                let installed_names = blocking(move || {
                    Ok(plugins::installed(&root_check)?
                        .into_iter()
                        .map(|plugin| plugin.name)
                        .collect::<Vec<_>>())
                })
                .await?;
                if installed_names.contains(&entry_name) && !force {
                    return Err(RpcError::new(
                        4090,
                        "exists",
                        format!(
                            "plugin '{entry_name}' is already installed; retry with force to reinstall"
                        ),
                    ));
                }
                let root_install = root.clone();
                let entry_for_install = entry.clone();
                let mut installed = hub_blocking(move || {
                    plugins::install(&root_install, &entry_for_install)
                })
                .await?;
                // The install has landed; what follows only adjusts its
                // enabled state. If that adjustment fails, the honest
                // reply reports the state actually on disk with a warning
                // instead of failing an install that succeeded (a client
                // retrying on that error would only meet "already
                // installed"). Rolling back via uninstall is not contained
                // either: it destroys the successful install -- and on a
                // forced reinstall, the prior plugin -- to satisfy a
                // post-step, and it writes the same record whose failure
                // likely just stopped `set_enabled`.
                let mut warnings: Vec<Value> = Vec::new();
                let mut state_uncertain = false;
                if enable == Some(false) && installed.enabled {
                    let root_disable = root.clone();
                    let name_disable = installed.name.clone();
                    match hub_blocking(move || {
                        plugins::set_enabled(&root_disable, &name_disable, false)
                    })
                    .await
                    {
                        Ok(()) => installed.enabled = false,
                        Err(error) => {
                            state_uncertain = true;
                            warnings.push(json!(format!(
                                "plugin '{}' was installed and remains enabled; disabling it failed: {}",
                                installed.name, error.message
                            )));
                        }
                    }
                } else if enable == Some(true) && !installed.enabled {
                    // A forced reinstall preserves the prior disabled state;
                    // honour an explicit enable through the same engine
                    // gate `toggle` uses, never by echoing the request.
                    let root_enable = root.clone();
                    let name_enable = installed.name.clone();
                    match hub_blocking(move || {
                        plugins::set_enabled(&root_enable, &name_enable, true)
                    })
                    .await
                    {
                        Ok(()) => installed.enabled = true,
                        Err(error) => {
                            state_uncertain = true;
                            warnings.push(json!(format!(
                                "plugin '{}' was installed and remains disabled; enabling it failed: {}",
                                installed.name, error.message
                            )));
                        }
                    }
                }
                if state_uncertain {
                    // Report the enabled flag the engine actually
                    // persisted, so the reply and the row below agree.
                    let root_actual = root.clone();
                    let name_actual = installed.name.clone();
                    if let Ok(Some(actual_enabled)) = blocking(move || {
                        Ok(plugins::installed(&root_actual)?
                            .into_iter()
                            .find(|plugin| plugin.name == name_actual)
                            .map(|plugin| plugin.enabled))
                    })
                    .await
                    {
                        installed.enabled = actual_enabled;
                    }
                }
                let enabled = installed.enabled;
                let row_name = installed.name.clone();
                let row = blocking(move || hub_row_for(&root, &row_name, private)).await?;
                Ok(json!({
                    "ok": true,
                    "name": installed.name,
                    "plugin_name": installed.name,
                    "enabled": enabled,
                    "sha": installed.sha,
                    "warnings": warnings,
                    "restart_required": false,
                    "gateway_reloaded": false,
                    "plugin": row,
                }))
            }
            "update" => {
                let name = hub_string(params, "name")?
                    .or(hub_string(params, "key")?)
                    .ok_or_else(|| RpcError::invalid("plugins.update requires a 'name'"))?;
                let root_read = root.clone();
                let name_read = name.clone();
                let found = blocking(move || {
                    Ok(plugin_records(&root_read)?
                        .into_iter()
                        .find(|(plugin, _)| plugin.name == name_read)
                        .map(|(plugin, provenance)| (plugin, provenance)))
                })
                .await?;
                let Some((record, provenance)) = found else {
                    return Err(RpcError::new(
                        4004,
                        "not_found",
                        format!("plugin '{name}' not found"),
                    ));
                };
                if provenance.state != plugins::ProvenanceState::Trusted {
                    return Err(RpcError::new(
                        4021,
                        "operation_failed",
                        provenance
                            .reason
                            .unwrap_or_else(|| "Plugin needs review".to_owned()),
                    ));
                }
                let root_catalog = root.clone();
                let name_catalog = name.clone();
                let entry = blocking(move || {
                    Ok(hub_catalog_map(&root_catalog)
                        .remove(&name_catalog)
                        .map(|row| row.entry))
                })
                .await?;
                let Some(entry) = entry else {
                    return Err(RpcError::new(
                        4021,
                        "operation_failed",
                        format!(
                            "plugin '{name}' is not in the local catalog, so there is no pin to update to"
                        ),
                    ));
                };
                if !plugins::update_available(&record, &entry.sha) {
                    return Ok(json!({
                        "ok": true,
                        "unchanged": true,
                        "name": name,
                        "plugin_name": name,
                        "sha": record.sha,
                        "warnings": [],
                    }));
                }
                let root_update = root.clone();
                let entry_update = entry.clone();
                let updated = hub_blocking(move || {
                    plugins::install(&root_update, &entry_update)
                })
                .await?;
                let row = blocking(move || hub_row_for(&root, &name, private)).await?;
                Ok(json!({
                    "ok": true,
                    "unchanged": false,
                    "name": updated.name,
                    "plugin_name": updated.name,
                    "sha": updated.sha,
                    "warnings": [],
                    "restart_required": false,
                    "gateway_reloaded": false,
                    "plugin": row,
                }))
            }
            "remove" => {
                let name = hub_string(params, "name")?
                    .or(hub_string(params, "key")?)
                    .ok_or_else(|| RpcError::invalid("plugins.remove requires a 'name'"))?;
                let root_read = root.clone();
                let name_read = name.clone();
                let found = blocking(move || {
                    let cleared = ProfileSettings::load(&root_read).is_ok_and(|settings| {
                        settings.memory_provider
                            == mercury_engine::settings::MemoryProvider::Plugin(
                                name_read.clone(),
                            )
                    });
                    Ok(plugin_records(&root_read)?
                        .iter()
                        .any(|(plugin, _)| plugin.name == name_read)
                        .then_some(cleared))
                })
                .await?;
                let Some(cleared) = found else {
                    return Err(RpcError::new(
                        4004,
                        "not_found",
                        format!("plugin '{name}' not found"),
                    ));
                };
                let root_remove = root.clone();
                let name_remove = name.clone();
                hub_blocking(move || plugins::uninstall(&root_remove, &name_remove)).await?;
                Ok(json!({
                    "ok": true,
                    "name": name,
                    "cleared_memory_provider": cleared,
                }))
            }
            "install_desktop"
            | "remove_desktop"
            | "settings"
            | "onboarding"
            | "presence"
            | "update_all"
            | "auto_update" => {
                Err(RpcError::unsupported(format!(
                    "plugins.manage action '{action}' is not available in Mercury"
                )))
            }
            _ => Err(RpcError::invalid(format!("unknown plugins action: {action}"))),
        }
    }

    /// `plugins.catalog.lookup`: one curated entry by name from the local
    /// catalog only (cached copy or bundled snapshot, filtered for this
    /// system and for withdrawn names by `plugins::updates::catalog`).
    /// This handler never fetches.
    pub(super) async fn plugins_catalog_lookup(
        self: &Arc<Self>,
        params: &Value,
        _peer: &Peer,
    ) -> RpcResult {
        let name = hub_string(params, "name")?.unwrap_or_default();
        if !hub_catalog_name_valid(&name) {
            return Ok(json!({"status": "invalid_name", "entry": Value::Null}));
        }
        let root = self.library.root().to_owned();
        blocking(move || {
            let rows = plugins::updates::catalog(&root);
            if rows.is_empty() {
                return Ok(json!({"status": "unavailable", "entry": Value::Null}));
            }
            Ok(rows
                .iter()
                .find(|row| row.name == name)
                .map_or_else(
                    || json!({"status": "unknown", "entry": Value::Null}),
                    |row| {
                        json!({
                            "status": "found",
                            "entry": {
                                "name": row.entry.name,
                                "repo": row.entry.repo,
                                "sha": row.entry.sha,
                                "subdir": row.entry.subdir,
                                "tier": "community",
                            },
                        })
                    },
                ))
        })
        .await
    }

    /// `skills.manage`: the local halves -- `list` groups the profile's
    /// installed catalog skills by category, `inspect` resolves a query
    /// in that same catalog. Hub search, browse, and install are deferred.
    pub(super) async fn skills_manage(
        self: &Arc<Self>,
        params: &Value,
        _peer: &Peer,
    ) -> RpcResult {
        let action = hub_action(params, "skills")?;
        let root = self.library.root().to_owned();
        match action.as_str() {
            "list" => blocking(move || hub_skills_list(&root)).await,
            "inspect" => {
                let query = hub_string(params, "query")?.unwrap_or_default();
                blocking(move || Ok(json!({"info": hub_skill_inspect(&root, &query)}))).await
            }
            "search" | "install" | "browse" => {
                Err(RpcError::unsupported(format!(
                    "skills.manage action '{action}' is not available in Mercury"
                )))
            }
            _ => Err(RpcError::invalid(format!("unknown skills action: {action}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugins_hub_repo_name_derivation() {
        // The last path segment, with an optional `.git` suffix:
        // a URL without the suffix names the plugin just the same.
        for repo in [
            "https://github.com/org/my-plugin",
            "https://github.com/org/my-plugin.git",
            "https://github.com/org/my-plugin/",
            "https://github.com/org/my-plugin.git/",
            "git@github.com:org/my-plugin",
            "git@github.com:org/my-plugin.git",
        ] {
            assert_eq!(hub_repo_name(repo), "my-plugin", "{repo}");
        }
        assert_eq!(hub_repo_name(""), "");
        assert_eq!(hub_repo_name("https://github.com/org/.git"), "");
    }

    #[test]
    fn plugins_hub_install_entry_accepts_non_git_url() {
        let dir = tempfile::tempdir().unwrap();
        let sha = "a".repeat(40);
        for repo in [
            "https://github.com/org/my-plugin",
            "https://github.com/org/my-plugin.git",
            "https://github.com/org/my-plugin/",
            "git@github.com:org/my-plugin.git",
        ] {
            let entry = hub_install_entry(dir.path(), Some(repo), None, Some(&sha)).unwrap();
            assert_eq!(entry.name, "my-plugin", "{repo}");
            assert_eq!(entry.repo, repo);
            assert_eq!(entry.sha, sha);
        }
        // A repository with no derivable name is refused by shape, and a
        // repository install still requires the exact 40-character ref.
        assert!(hub_install_entry(dir.path(), Some("https://github.com/org/.git"), None, Some(&sha)).is_err());
        assert!(hub_install_entry(dir.path(), Some("https://github.com/org/my-plugin"), None, None).is_err());
    }
}

