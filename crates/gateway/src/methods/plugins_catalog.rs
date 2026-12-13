//! `plugins.catalog.lookup`: one curated catalog entry by name, in the
//! pinned `PluginCatalogLookupResult` shape (`found` carries `entry`;
//! `unknown`, `invalid_name`, and `unavailable` carry a null entry).
//!
//! The lookup reads the same engine catalog `plugins.manage` resolves
//! install entries from: the last fetched copy when one is cached,
//! otherwise the bundled fallback, with withdrawn plugins and plugins
//! that do not run on this system already excluded by the engine. A
//! name that catalog does not offer therefore answers `unknown`,
//! including a withdrawn name. `unavailable` answers when that catalog
//! offers no entries at all, which with the embedded fallback means no
//! readable catalog could be loaded. Malformed names answer
//! `invalid_name` in the result instead of a JSON-RPC error; missing or
//! mistyped params stay typed-invalid.
//!
//! The found entry carries exactly the install fields the engine
//! catalog stores (`name`, `repo`, `sha`, `subdir`, each already
//! validated when the catalog was parsed). The contract `tier` field
//! has no engine source at this revision — catalog rows store no tier —
//! so it is omitted and the schema default applies on the client, the
//! same honest omission the `plugins.manage` hub rows make for their
//! catalog tier. Read-only discovery like `plugins.list`: no write gate
//! applies, and the name is trimmed like a `catalog_name` is there.
use super::*;

const PLUGINS_CATALOG_LOOKUP_KEYS: &[&str] = &["name", "profile"];

impl Shared {
    pub(super) async fn rpc_plugins_catalog_lookup(&self, params: &Value) -> RpcResult {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        if object
            .keys()
            .any(|key| !PLUGINS_CATALOG_LOOKUP_KEYS.contains(&key.as_str()))
        {
            return Err(RpcError::invalid("Unknown plugins.catalog.lookup parameter"));
        }
        let _profile = optional_string(params, "profile")?;
        let name = required_string(params, "name")?.trim();
        let root = self.library.root().to_path_buf();
        let catalog = blocking(move || Ok(plugins::updates::catalog(&root))).await?;
        Ok(catalog_lookup_value(&catalog, name))
    }
}

/// The lookup result for an already-trimmed name over one catalog
/// snapshot. Validity is judged before availability, so a malformed
/// name answers `invalid_name` even when no catalog could be loaded.
pub(super) fn catalog_lookup_value(catalog: &[plugins::updates::Row], name: &str) -> Value {
    if !plugins::valid_name(name) {
        return json!({"status": "invalid_name", "entry": Value::Null});
    }
    if catalog.is_empty() {
        return json!({"status": "unavailable", "entry": Value::Null});
    }
    match catalog.iter().find(|row| row.name == name) {
        Some(row) => json!({
            "status": "found",
            "entry": {
                "name": row.entry.name.clone(),
                "repo": row.entry.repo.clone(),
                "sha": row.entry.sha.clone(),
                "subdir": row.entry.subdir.clone(),
            },
        }),
        None => json!({"status": "unknown", "entry": Value::Null}),
    }
}
