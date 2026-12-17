use super::*;

/// Only profile scope is served: this gateway holds one profile, and there
/// is no session-owned connector operation to scope a read to. An account
/// owner names that same profile scope; anything else is refused.
fn connector_params(params: &Value, allowed: &[&str], method: &str) -> Result<(), RpcError> {
    if params.is_null() {
        return Ok(());
    }
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid(format!("{method} params must be an object")))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(RpcError::invalid(format!("{method} accepts only {}", allowed.join(", "))));
    }
    // Accepted for contract shape; this gateway serves one profile.
    let _profile = optional_string(params, "profile")?;
    Ok(())
}

fn connector_list_owner(params: &Value) -> Result<(), RpcError> {
    let owner = &params["owner"];
    if owner.is_null() {
        return Ok(());
    }
    let owner = owner
        .as_object()
        .ok_or_else(|| RpcError::invalid("owner must be an object"))?;
    if owner.keys().any(|key| key != "type") || owner.get("type").and_then(Value::as_str) != Some("account") {
        return Err(RpcError::invalid("connectors.list serves profile scope only"));
    }
    Ok(())
}

/// A content digest for the `etag`/`revision` fields: Mercury keeps no
/// toolkit version, etag or policy revision at rest for its connectors, so
/// the digest of the real inputs stands in and is never presented as stored.
fn connector_digest(parts: &[&str]) -> String {
    let joined = parts.join("\n");
    ring::digest::digest(&ring::digest::SHA256, joined.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Length-prefixed encoding of a name list: each entry contributes its byte
/// length and content, so `["a,b"]` and `["a", "b"]` never encode alike.
fn connector_length_prefixed(entries: &[String]) -> String {
    entries
        .iter()
        .map(|entry| format!("{}:{}", entry.len(), entry))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A filter `include` encoding that keeps an absent list distinct from an
/// explicit empty one (the engine keeps none under the latter).
fn connector_include_encoding(include: &Option<Vec<String>>) -> String {
    match include {
        None => "include:none".to_owned(),
        Some(entries) => format!("include:some:{}", connector_length_prefixed(entries)),
    }
}

/// The private profile client: a local native peer that is not acting as a
/// team member (the sibling idiom in the dispatch and authority paths).
fn connector_peer_is_private(peer: &Peer) -> bool {
    peer.local_native && peer.member.is_none()
}

/// First row wins a slug in `connectors.list` (see the precedence note on
/// `connectors_catalog`): later rows with an already-seen connector name
/// are dropped, never shadow the canonical row.
fn connector_push_row(rows: &mut Vec<Value>, seen: &mut Vec<String>, row: Value) {
    let slug = row["connector"].as_str().unwrap_or_default().to_owned();
    if !slug.is_empty() && !seen.contains(&slug) {
        seen.push(slug);
        rows.push(row);
    }
}

fn connector_fetched_at() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn connector_not_found(slug: &str) -> RpcError {
    RpcError::new(4064, "not_found", format!("connector '{slug}' not found"))
}

/// The profile connector substrates Mercury actually holds, loaded once per
/// read: the profile HTTP MCP endpoint summary, profile settings, and the
/// installed-plugin records (whose non-python servers are MCP connectors).
/// Only credential presence and public connector metadata are exposed.
struct ConnectorSnapshot {
    summary: mercury_engine::connector::Summary,
    settings: ProfileSettings,
    settings_stored: bool,
    records: Vec<(plugins::Installed, plugins::ProvenanceStatus)>,
    named: Vec<mercury_engine::mcp_store::Server>,
    http_plugins: std::collections::BTreeSet<(String, String)>,
}

impl ConnectorSnapshot {
    async fn load(root: PathBuf) -> Result<Self, RpcError> {
        // Load failures keep one static text for every peer: the raw store
        // errors name profile files and inputs a reader must not learn.
        blocking(move || {
            let settings_stored = root.join("agent-settings.json").exists();
            let records = plugin_records(&root)?;
            let http_plugins = records.iter().filter(|(_, proof)| proof.state == plugins::ProvenanceState::Trusted)
                .flat_map(|(plugin, _)| {
                    plugins::http_servers(&root, &plugin.name).unwrap_or_default().into_iter()
                        .map(|(server, _)| (plugin.name.clone(), server))
                })
                .collect();
            let named = mercury_engine::connector::servers(&root)?;
            Ok(Self {
                summary: mercury_engine::connector::summary(&root)?,
                settings: ProfileSettings::load(&root)?,
                settings_stored,
                records,
                named,
                http_plugins,
            })
        })
        .await
        .map_err(|_| RpcError::internal("Connector state could not be loaded"))
    }

    fn mcp_filter(&self) -> Option<&mercury_engine::settings::McpToolFilter> {
        connector_policy_filter(&self.settings, &self.summary.url)
    }

    fn plugin_probe_supported(&self, plugin: &str, server: &str) -> bool {
        self.http_plugins.contains(&(plugin.to_owned(), server.to_owned()))
    }

    fn named_servers(&self) -> impl Iterator<Item = &mercury_engine::mcp_store::Server> {
        self.named.iter().filter(|server| server.name != mercury_engine::mcp_store::DEFAULT_NAME)
    }
    /// The plugin MCP server names Mercury can serve, in record order.
    fn plugin_servers(&self) -> impl Iterator<Item = (&plugins::Installed, &str)> {
        self.records.iter().flat_map(|(plugin, _)| {
            plugin
                .servers
                .iter()
                .filter(|server| *server != "python")
                .map(move |server| (plugin, server.as_str()))
        })
    }
}

/// The `connectors.tools` etag seed for the profile MCP endpoint: the slug,
/// the endpoint identity, the enabled state, credential presence (never a
/// credential value), and the tool filter with length-prefixed entries, so
/// an absent include differs from an empty one and comma-bearing names
/// cannot collide with split ones.
fn connector_mcp_etag_seed(slug: &str, snapshot: &ConnectorSnapshot) -> Vec<String> {
    let filter = snapshot.mcp_filter();
    vec![
        format!("slug:{}", connector_length_prefixed(&[slug.to_owned()])),
        format!("url:{}", snapshot.summary.url),
        format!("enabled:{}", snapshot.settings.connect_profile_mcp()),
        format!("has_token:{}", snapshot.summary.has_token),
        match filter {
            None => "filter:none".to_owned(),
            Some(filter) => connector_include_encoding(&filter.include),
        },
        format!(
            "exclude:{}",
            match filter {
                None => "none".to_owned(),
                Some(filter) => connector_length_prefixed(&filter.exclude),
            }
        ),
    ]
}

fn connector_empty_tools(slug: &str, etag_seed: &[&str], stale: bool) -> Value {
    json!({
        "connector": slug,
        "toolkit_version": "",
        "etag": connector_digest(etag_seed),
        "fetched_at": connector_fetched_at(),
        "source": "cache",
        "stale": stale,
        "tool_discovery": if stale { "unavailable" } else { "none" },
        "tools": [],
    })
}

fn connector_live_tools(slug: &str, etag_seed: &[&str], tools: Vec<Value>, no_auth: bool) -> Value {
    let rows: Vec<Value> = tools.iter().map(|tool| json!({
        "slug": slug,
        "name": tool["name"].as_str().unwrap_or_default(),
        "description": tool["description"].as_str().unwrap_or_default(),
        "facet": "unclassified",
        "hints": [],
        "categories": [],
        "no_auth": no_auth,
        "deprecated": false,
    })).collect();
    let body = json!(rows).to_string();
    let mut keyed = etag_seed.to_vec();
    keyed.push(&body);
    json!({
        "connector": slug,
        "toolkit_version": "",
        "etag": connector_digest(&keyed),
        "fetched_at": connector_fetched_at(),
        "source": "network",
        "stale": false,
        "tool_discovery": "live",
        "tools": rows,
    })
}
/// The tool filter `connectors.policy.get` reports and
/// `connectors.policy.set` writes: the entry for the profile endpoint's
/// canonical URL, or none when no endpoint is configured.
fn connector_policy_filter<'a>(
    settings: &'a ProfileSettings,
    url: &str,
) -> Option<&'a mercury_engine::settings::McpToolFilter> {
    if url.is_empty() {
        return None;
    }
    settings.mcp_server_settings.get(url).map(|server| &server.tools)
}

/// The `connectors.policy.get` revision for one settings value: a digest
/// of the canonical effective inputs (see the get handler). Shared with
/// the set handler's optimistic-concurrency check so both sides always
/// hash the same inputs.
fn connector_policy_revision(settings: &ProfileSettings, url: &str) -> String {
    let filter = connector_policy_filter(settings, url);
    let enabled = settings.connect_profile_mcp();
    let revision_inputs: Vec<String> = vec![
        format!("enabled:{enabled}"),
        format!("endpoint:{url}"),
        format!("mcp_tools:{}", settings.mcp_tools),
        format!("external_memory_connector:{}", settings.external_memory_connector),
        format!(
            "memory_provider_external:{}",
            settings.memory_provider == mercury_engine::settings::MemoryProvider::External
        ),
        format!("memory_tool:{}", settings.memory_tool),
        match filter {
            None => "filter:none".to_owned(),
            Some(filter) => connector_include_encoding(&filter.include),
        },
        format!(
            "exclude:{}",
            match filter {
                None => "none".to_owned(),
                Some(filter) => connector_length_prefixed(&filter.exclude),
            }
        ),
    ];
    connector_digest(&revision_inputs.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The policy view `connectors.policy.get` renders from one settings
/// value: (revision, member-layer body, effective policy). Extracted
/// verbatim from the get handler so the set handler returns exactly the
/// view a re-read would show.
fn connector_policy_view(settings: &ProfileSettings, url: &str, stored: bool) -> (String, Value, Value) {
    let filter = connector_policy_filter(settings, url);
    let enabled = settings.connect_profile_mcp();
    let mut tags = serde_json::Map::new();
    if let Some(filter) = filter {
        if let Some(include) = &filter.include {
            tags.insert("enable".to_owned(), json!(include));
        }
        if !filter.exclude.is_empty() {
            tags.insert("disable".to_owned(), json!(filter.exclude));
        }
    }
    let tags = (!tags.is_empty()).then(|| Value::Object(tags));
    let mut body = if !enabled {
        json!({"mode": "deny-all"})
    } else if let Some(filter) = filter.filter(|filter| filter.include.is_some()) {
        let include = filter.include.as_ref().unwrap();
        let mut body = json!({
            "mode": if include.is_empty() { "allow-nothing" } else { "allow" },
            "connectors": ["mcp"],
            "tools": {"mcp": include},
        });
        if let Some(tags) = tags {
            body["tags"] = tags;
        }
        body
    } else if let Some(filter) = filter.filter(|filter| !filter.exclude.is_empty()) {
        let mut body = json!({
            "mode": "deny",
            "disabled_connectors": [],
            "tools": {"mcp": filter.exclude},
        });
        if let Some(tags) = tags {
            body["tags"] = tags;
        }
        body
    } else {
        json!({"mode": "unrestricted"})
    };
    body["applies_to"] = json!("profile_mcp");
    body["stored"] = json!(stored);
    let revision = connector_policy_revision(settings, url);
    let mut effective = body.clone();
    effective["version"] = json!(1);
    effective["revision"] = json!(revision);
    effective["issued_at_ms"] = json!(chrono::Utc::now().timestamp_millis());
    (revision, body, effective)
}

/// One parsed `connectors.policy.set` change. Only the profile MCP
/// connector carries settings-backed policy Mercury applies (the
/// `mcp_tools` gate and its per-endpoint tool filter); every other
/// connector slug is refused at parse time rather than persisted to a
/// store `policy.get` never reads.
#[derive(Clone)]
enum ConnectorPolicyChange {
    Connector { enabled: bool },
    Tools { disabled_tools: Vec<String> },
}

fn connector_policy_change(params: &Value) -> Result<ConnectorPolicyChange, RpcError> {
    let change = params
        .get("change")
        .filter(|value| !value.is_null())
        .ok_or_else(|| RpcError::invalid("change is required"))?;
    let object = change
        .as_object()
        .ok_or_else(|| RpcError::invalid("change must be an object"))?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid("change type must be a string"))?;
    let allowed: &[&str] = match kind {
        "connector" => &["type", "connector", "enabled"],
        "tools" => &["type", "connector", "disabled_tools"],
        _ => return Err(RpcError::invalid("change type must be connector or tools")),
    };
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(RpcError::invalid(format!(
            "change type {kind} accepts only {}",
            allowed.join(", ")
        )));
    }
    let connector = object
        .get("connector")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid("change connector must be a string"))?;
    if connector != "mcp" {
        return Err(RpcError::invalid(format!(
            "connector '{connector}' has no Mercury connector policy"
        )));
    }
    match kind {
        "connector" => {
            let enabled = object
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| RpcError::invalid("enabled must be a boolean"))?;
            Ok(ConnectorPolicyChange::Connector { enabled })
        }
        _ => {
            let disabled = object
                .get("disabled_tools")
                .filter(|value| !value.is_null())
                .ok_or_else(|| RpcError::invalid("disabled_tools is required"))?
                .as_array()
                .ok_or_else(|| RpcError::invalid("disabled_tools must be an array"))?;
            // Contract ceiling first, then the engine filter limits, so a
            // refusal here is always a params error, never a persist error.
            if disabled.len() > 2000 {
                return Err(RpcError::invalid("disabled_tools holds at most 2000 names"));
            }
            if disabled.len() > 256 {
                return Err(RpcError::invalid("An MCP tool filter can hold at most 256 names"));
            }
            let mut names = Vec::with_capacity(disabled.len());
            for entry in disabled {
                let name = entry
                    .as_str()
                    .ok_or_else(|| RpcError::invalid("disabled_tools entries must be strings"))?;
                if name.trim().is_empty() || name.len() > 128 {
                    return Err(RpcError::invalid("MCP tool filter names must be 1 to 128 characters"));
                }
                names.push(name.to_owned());
            }
            Ok(ConnectorPolicyChange::Tools { disabled_tools: names })
        }
    }
}

impl Shared {
    /// `connectors.catalog`: the connector kinds this gateway can actually
    /// serve — the profile HTTP MCP endpoint, each installed plugin's MCP
    /// servers, and (for the private profile client only, like
    /// `telegram.status` and `messaging.profile.settings`) the native
    /// Telegram connector and the messaging platforms registered here.
    /// Mercury holds no hosted-app connector substrate, so no hosted slug
    /// is ever listed.
    ///
    /// One precedence order serves catalog, list and tools alike: the
    /// profile MCP endpoint, then telegram, then messaging connections,
    /// then plugin servers. First row wins a slug, so a plugin server
    /// named `mcp` or `telegram` never shadows the canonical connector.
    /// A messaging row's slug is the connection name `connectors.tools`
    /// resolves (the platform only for an unnamed connection).
    pub(super) async fn connectors_catalog(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        connector_params(params, &["profile"], "connectors.catalog")?;
        let snapshot = ConnectorSnapshot::load(self.library.root().to_path_buf()).await?;
        let mut rows: Vec<Value> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let mut push = |row: Value| {
            let slug = row["slug"].as_str().unwrap_or_default().to_owned();
            if !slug.is_empty() && !seen.contains(&slug) {
                seen.push(slug);
                rows.push(row);
            }
        };
        push(json!({"slug": "mcp", "name": "MCP server",
            "description": "Profile HTTP MCP endpoint Mercury connects to per turn",
            "category": "mcp", "logo_url": Value::Null,
            "tool_discovery": "live", "policy_controls": ["profile_enabled", "tool_filter"]}));
        for server in snapshot.named_servers() {
            push(json!({"slug": server.name, "name": server.name,
                "description": "Named profile HTTP MCP endpoint",
                "category": "mcp", "logo_url": Value::Null,
                "tool_discovery": if server.enabled && snapshot.settings.connect_profile_mcp() { "live" } else { "unavailable" }, "policy_controls": []}));
        }
        if connector_peer_is_private(peer) {
            push(json!({"slug": "telegram", "name": "Telegram",
                "description": "Telegram bot connector served by the native Telegram host",
                "category": "messaging", "logo_url": Value::Null, "tool_discovery": "none", "policy_controls": []}));
            // Configured connections list under the name tools resolves;
            // stock platforms with no configured connection are servable
            // kinds under their platform slug.
            let connections = self.messaging.settings().await.map_err(RpcError::internal)?;
            let covered: Vec<String> = connections.iter().map(|connection| connection.platform.clone()).collect();
            for connection in &connections {
                let slug = if connection.name.is_empty() {
                    connection.platform.clone()
                } else {
                    connection.name.clone()
                };
                push(json!({"slug": slug, "name": slug,
                    "description": "Messaging connector platform Mercury can serve",
                    "category": "messaging", "logo_url": Value::Null, "tool_discovery": "none", "policy_controls": []}));
            }
            for method in self.messaging.stock_methods() {
                let Some(platform) = method
                    .strip_prefix("messaging.profile.")
                    .and_then(|rest| rest.rsplit_once('.').map(|(platform, _)| platform))
                    .filter(|_| method.ends_with(".list"))
                else {
                    continue;
                };
                if !covered.iter().any(|covered| covered == platform) {
                    push(json!({"slug": platform, "name": platform,
                        "description": "Messaging connector platform Mercury can serve",
                        "category": "messaging", "logo_url": Value::Null, "tool_discovery": "none", "policy_controls": []}));
                }
            }
        }
        for (plugin, server) in snapshot.plugin_servers() {
            push(json!({"slug": server, "name": server,
                "description": format!("MCP server provided by plugin '{}'", plugin.name),
                "category": "plugin", "logo_url": Value::Null, "plugin": plugin.name,
                "tool_discovery": if snapshot.plugin_probe_supported(&plugin.name, server) { "live" } else { "unavailable" },
                "policy_controls": []}));
        }
        Ok(json!({"connectors": rows}))
    }

    /// `connectors.list`: the configured connectors and their state.
    /// Mercury holds no persistent MCP or plugin connection (both connect
    /// per turn), so those rows report `connected: false` and a
    /// configured/disabled status, exactly as `mcp.servers.status` does.
    /// Rows carry no credential value — the profile endpoint reports
    /// `has_token` only, and the Telegram row reports `has_token` from the
    /// saved settings without ever echoing the token. The Telegram and
    /// messaging rows stay behind the private profile client, like their
    /// own status methods; a non-private peer sees the MCP-family rows only.
    /// Rows follow the catalog precedence order (MCP endpoint, telegram,
    /// messaging, plugins) and are deduplicated by slug, first row winning.
    pub(super) async fn connectors_list(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        connector_params(params, &["profile", "owner"], "connectors.list")?;
        connector_list_owner(params)?;
        let root = self.library.root().to_owned();
        let snapshot = ConnectorSnapshot::load(root.clone()).await?;
        let mut rows: Vec<Value> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        if !snapshot.summary.url.is_empty() {
            let enabled = snapshot.settings.connect_profile_mcp() && snapshot.named.iter().find(|entry| entry.name == "mcp").is_some_and(|entry| entry.enabled);
            let disabled_tools: Vec<String> = match snapshot.mcp_filter() {
                // An allowlist filter hides every tool it does not name;
                // which tools those are is the server's list, not ours.
                Some(filter) if filter.include.is_none() => filter.exclude.clone(),
                _ => Vec::new(),
            };
            connector_push_row(&mut rows, &mut seen, json!({
                "connector": "mcp",
                "tool_discovery": if enabled { "live" } else { "unavailable" },
                "policy_controls": ["profile_enabled", "tool_filter"],
                "enabled": enabled,
                "connected": false,
                "connection_status": if enabled { "configured" } else { "disabled" },
                "status_reason": Value::Null,
                "gateway_disabled_tools": disabled_tools,
                "transport": "http",
                "url": snapshot.summary.url,
                "has_token": snapshot.summary.has_token,
                "source": if snapshot.summary.environment { "environment" } else { "profile" },
                "needs_auth": false,
            }));
        }
        if snapshot.summary.url.is_empty() {
            // The default slug remains reserved while the connector is unconfigured.
            seen.push("mcp".to_owned());
        }
        for server in snapshot.named_servers() {
            let enabled = server.enabled && snapshot.settings.connect_profile_mcp();
            connector_push_row(&mut rows, &mut seen, json!({
                "connector": server.name,
                "enabled": enabled,
                "connected": false,
                "connection_status": if enabled { "configured" } else { "disabled" },
                "transport": "http",
                "source": "profile",
                "tool_discovery": if enabled { "live" } else { "unavailable" },
                "policy_controls": [],
            }));
        }
        if connector_peer_is_private(peer) {
            // Telegram is configured exactly when the native host holds
            // saved settings; the row reports the token's presence only.
            let telegram = blocking({
                let root = root.clone();
                move || {
                    Ok::<_, anyhow::Error>(
                        mercury_telegram::Store::new(&root)
                            .load_settings()
                            .map_err(|_| anyhow::anyhow!("Could not load saved Telegram settings"))?,
                    )
                }
            })
            .await?;
            if let Some(settings) = telegram {
                let status = self.telegram.status().await.map_err(RpcError::internal)?;
                let connected = status["connected"].as_bool().unwrap_or(false);
                connector_push_row(&mut rows, &mut seen, json!({
                    "connector": "telegram",
                    "enabled": settings.enabled,
                    "connected": connected,
                    "connection_status": if connected { "active" } else if settings.enabled { "pending" } else { "inactive" },
                    "status_reason": Value::Null,
                    "gateway_disabled_tools": [],
                    "has_token": settings.token.is_some(),
                    "agent_replies": settings.agent_replies,
                    "bot": settings.bot,
                }));
            }
            if !seen.iter().any(|slug| slug == "telegram") {
                seen.push("telegram".to_owned());
            }
            let status = self
                .messaging
                .status(&self.profile_id)
                .await
                .map_err(RpcError::internal)?;
            if let Some(connections) = status["connections"].as_array() {
                for connection in connections {
                    let name = connection["name"].as_str().unwrap_or_default();
                    let health = connection["health"].as_str().unwrap_or_default();
                    connector_push_row(&mut rows, &mut seen, json!({
                        "connector": name,
                        "enabled": connection["enabled"].as_bool().unwrap_or(false),
                        "connected": health == "ready",
                        "connection_status": match health {
                            "ready" => "active",
                            "connecting" | "backoff" => "pending",
                            "stopped" => "inactive",
                            _ => "failed",
                        },
                        "status_reason": Value::Null,
                        "gateway_disabled_tools": [],
                        "platform": connection["platform"],
                        "health": health,
                        "revision": connection["revision"],
                    }));
                }
            }
        }
        for (plugin, provenance) in &snapshot.records {
            let enabled = snapshot.settings.mcp_tools && plugin.enabled && provenance.state == plugins::ProvenanceState::Trusted;
            for server in plugin.servers.iter().filter(|server| *server != "python") {
                connector_push_row(&mut rows, &mut seen, json!({
                    "connector": server,
                    "enabled": enabled,
                    "connected": false,
                    "connection_status": if enabled { "configured" } else { "disabled" },
                    "status_reason": Value::Null,
                    "gateway_disabled_tools": [],
                    "transport": "plugin",
                    "source": "plugin",
                    "plugin": plugin.name,
                    "tool_discovery": if enabled && snapshot.plugin_probe_supported(&plugin.name, server) { "live" } else { "unavailable" },
                    "policy_controls": [],
                    "needs_auth": false,
                }));
            }
        }
        Ok(json!({"available": true, "connectors": rows}))
    }

    /// `connectors.tools`: the tools one configured connector exposes.
    /// A private client can probe a configured HTTP server. Disabled and
    /// unsupported connectors never open a connection. Messaging connectors
    /// have no callable tools. The gateway does not keep a live tool cache.
    pub(super) async fn connectors_tools(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        connector_params(params, &["profile", "slug", "refresh"], "connectors.tools")?;
        let slug = required_string(params, "slug")?.trim().to_owned();
        if slug.is_empty() {
            return Err(RpcError::invalid("slug is required"));
        }
        if let Some(refresh) = params.get("refresh").filter(|value| !value.is_null())
            && refresh.as_bool().is_none()
        {
            return Err(RpcError::invalid("refresh must be a boolean"));
        }
        // One precedence order resolves slugs (see `connectors_catalog`):
        // the MCP endpoint, then telegram, then messaging connections,
        // then plugin servers. The `mcp` slug refuses every non-private
        // peer uniformly — before configured, enabled or load state can
        // distinguish the answer.
        if slug == "mcp" && !connector_peer_is_private(peer) {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "Probing a connector requires the private profile client",
            ));
        }
        let root = self.library.root().to_owned();
        let snapshot = ConnectorSnapshot::load(root.clone()).await?;
        if let Some(server) = snapshot.named.iter().find(|entry| entry.name == slug) {
            if !connector_peer_is_private(peer) {
                return Err(RpcError::new(4403, "permission_denied", "Probing a connector requires the private profile client"));
            }
            let seed = if slug == "mcp" {
                connector_mcp_etag_seed(&slug, &snapshot)
            } else {
                vec![slug.clone(), server.url.clone(), server.enabled.to_string()]
            };
            let seed = seed.iter().map(String::as_str).collect::<Vec<_>>();
            if !server.enabled || !snapshot.settings.connect_profile_mcp() {
                return Ok(connector_empty_tools(&slug, &seed, true));
            }
            let tools = tokio::time::timeout(
                std::time::Duration::from_secs(20), mercury_engine::connector::probe_named(&root, &slug),
            ).await;
            return match tools {
                Ok(Ok(tools)) => Ok(connector_live_tools(&slug, &seed, tools, server.auth() == "none")),
                _ => Err(RpcError::internal("MCP server did not answer the probe handshake")),
            };
        }
        if slug == "mcp" {
            return Err(connector_not_found(&slug));
        }
        if connector_peer_is_private(peer) {
            if slug == "telegram" {
                let configured = blocking({
                    let root = root.clone();
                    move || {
                        Ok::<_, anyhow::Error>(
                            mercury_telegram::Store::new(&root)
                                .load_settings()
                                .map_err(|_| anyhow::anyhow!("Could not load saved Telegram settings"))?
                                .is_some(),
                        )
                    }
                })
                .await?;
                if configured {
                    return Ok(connector_empty_tools(&slug, &[&slug], false));
                }
                return Err(connector_not_found(&slug));
            }
            // A messaging connection resolves under its name, or under its
            // platform when unnamed — the slugs the catalog lists.
            let connections = self.messaging.settings().await.map_err(RpcError::internal)?;
            if connections.iter().any(|connection| {
                connection.name == slug || (connection.name.is_empty() && connection.platform == slug)
            }) {
                return Ok(connector_empty_tools(&slug, &[&slug], false));
            }
        }
        if let Some((plugin, provenance)) = snapshot.records.iter().find(|(plugin, _)| {
            slug != "python" && plugin.servers.iter().any(|server| server == &slug)
        }) {
            let seed = [&slug[..], &plugin.name[..], &plugin.sha[..]];
            if !snapshot.settings.mcp_tools || !plugin.enabled || provenance.state != plugins::ProvenanceState::Trusted
                || !snapshot.plugin_probe_supported(&plugin.name, &slug)
            {
                return Ok(connector_empty_tools(&slug, &seed, true));
            }
            if !connector_peer_is_private(peer) {
                return Err(RpcError::new(4403, "permission_denied", "Probing a connector requires the private profile client"));
            }
            let tools = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                plugins::probe_http_connector(&self.library, &plugin.name, &slug),
            ).await;
            return match tools {
                Ok(Ok(tools)) => Ok(connector_live_tools(&slug, &seed, tools, false)),
                _ => Err(RpcError::internal("Plugin HTTP connector did not answer the probe handshake")),
            };
        }
        Err(connector_not_found(&slug))
    }

    /// `connectors.policy.get`: the connector routing policy Mercury
    /// actually applies, read from the loaded profile settings — the
    /// `mcp_tools` gate and the per-endpoint tool filter
    /// (`connect_profile_mcp` and `McpToolFilter::allows` are the engine
    /// rules this mirrors). Mercury has no organization or role layers,
    /// so the single layer is the profile (member) layer, named by
    /// `applies_to: "profile_mcp"`; its revision is a digest of the
    /// canonical effective inputs, and `issued_at_ms` is when this
    /// effective policy was read. Nothing here is a stored policy
    /// document: with no settings file the engine defaults apply and are
    /// reported as the effective policy they are, with `stored: false`
    /// saying no settings file stood behind the read. An explicit empty
    /// `include` keeps no tool in the engine, so it reports
    /// `allow-nothing`, never an allow with an empty tool list.
    pub(super) async fn connectors_policy_get(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        connector_params(params, &["profile"], "connectors.policy.get")?;
        let _ = peer;
        let snapshot = ConnectorSnapshot::load(self.library.root().to_path_buf()).await?;
        let (revision, body, effective) =
            connector_policy_view(&snapshot.settings, &snapshot.summary.url, snapshot.settings_stored);
        Ok(json!({
            "layers": [{"kind": "member", "revision": revision, "body": body}],
            "effective": effective,
        }))
    }

    /// `connectors.policy.set`: apply one scoped profile connector policy
    /// change to the same profile settings `connectors.policy.get`
    /// reads, so a set always round-trips through a get. A `connector`
    /// change flips the `mcp_tools` master gate (the engine's
    /// external-memory gate still applies on top of it, exactly as the
    /// get revision reports); a `tools` change replaces the endpoint
    /// filter's exclude list, which is the disabled-tools list the
    /// contract sends. While an allowlist (`include`) filter stands, a
    /// `tools` change is refused instead: writing it would clear the
    /// allowlist and silently flip allow mode to deny mode. Only
    /// connector `mcp` carries policy Mercury applies, so other slugs
    /// are refused.
    ///
    /// `expected_revision` is compared literally to the current get
    /// revision inside the settings lock: Mercury's revision is a
    /// content digest, not the contract's ULID shape, so no pattern is
    /// enforced — a value that is not the current revision (ULID-shaped
    /// or not) is a conflict, never a silent overwrite. The check and
    /// the write are one `ProfileSettings::transact`, whose locked
    /// re-read and atomic persist are the rollback boundary: a failed
    /// save leaves the previous settings standing. PRIVATE-gated in
    /// dispatch like `config.set`, and kept off `member_profile_read`
    /// like the connector reads, so only the private profile client
    /// reaches this handler. No credential is read or written here.
    pub(super) async fn connectors_policy_set(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let _ = peer;
        connector_params(params, &["profile", "change", "expected_revision"], "connectors.policy.set")?;
        let expected = required_string(params, "expected_revision")?.to_owned();
        if expected.trim().is_empty() {
            return Err(RpcError::invalid("expected_revision is required"));
        }
        let change = connector_policy_change(params)?;
        let root = self.library.root().to_owned();
        let url = blocking({
            let root = root.clone();
            move || mercury_engine::connector::summary(&root)
        })
        .await
        .map_err(|_| RpcError::internal("Connector state could not be loaded"))?
        .url;
        if matches!(change, ConnectorPolicyChange::Tools { .. }) && url.is_empty() {
            return Err(RpcError::invalid(
                "connector 'mcp' tool policy needs a configured MCP endpoint",
            ));
        }
        use std::sync::{
            Arc as StdArc,
            atomic::{AtomicBool, Ordering},
        };
        let applied = StdArc::new(AtomicBool::new(false));
        let include_refused = StdArc::new(AtomicBool::new(false));
        let load_failed = StdArc::new(AtomicBool::new(false));
        let next = blocking({
            let root = root.clone();
            let profile = self.library.clone();
            let url = url.clone();
            let applied = applied.clone();
            let include_refused = include_refused.clone();
            let load_failed = load_failed.clone();
            move || {
                let settings = ProfileSettings::transact(&profile, |previous| {
                    // Re-read the endpoint inside the settings lock: the
                    // URL read above can be stale by the time the lock is
                    // taken, and keying the revision check or the filter
                    // write by a superseded URL would check one endpoint
                    // and write another. A changed URL takes the conflict
                    // path below and writes nothing.
                    let inner_url = match mercury_engine::connector::summary(&root) {
                        Ok(summary) => summary.url,
                        Err(_) => {
                            load_failed.store(true, Ordering::SeqCst);
                            return Ok(previous.clone());
                        }
                    };
                    if inner_url != url {
                        return Ok(previous.clone());
                    }
                    if connector_policy_revision(previous, &inner_url) != expected {
                        // Stale expectation: report the untouched settings
                        // and let the caller answer the conflict. Nothing
                        // is written on this path.
                        return Ok(previous.clone());
                    }
                    if matches!(change, ConnectorPolicyChange::Tools { .. })
                        && connector_policy_filter(previous, &inner_url)
                            .is_some_and(|filter| filter.include.is_some())
                    {
                        // Writing the disabled list here would clear the
                        // allowlist and flip allow mode to deny mode.
                        // Refuse until the allowlist is cleared first.
                        include_refused.store(true, Ordering::SeqCst);
                        return Ok(previous.clone());
                    }
                    applied.store(true, Ordering::SeqCst);
                    let mut next = previous.clone();
                    match &change {
                        ConnectorPolicyChange::Connector { enabled } => next.mcp_tools = *enabled,
                        ConnectorPolicyChange::Tools { disabled_tools } => {
                            next.mcp_server_settings
                                .entry(inner_url.clone())
                                .or_default()
                                .tools = mercury_engine::settings::McpToolFilter {
                                include: None,
                                exclude: disabled_tools.clone(),
                            };
                        }
                    }
                    Ok(next)
                })?;
                Ok((settings, root.join("agent-settings.json").exists()))
            }
        })
        .await
        .map_err(|_| RpcError::internal("Connector policy could not be saved"))?;
        if load_failed.load(Ordering::SeqCst) {
            return Err(RpcError::internal("Connector state could not be loaded"));
        }
        if include_refused.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                4409,
                "policy_conflict",
                "Connector tool policy currently has an allowlist; clear the allowlist before setting disabled tools",
            ));
        }
        if !applied.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                4409,
                "policy_conflict",
                "Connector policy changed since it was read; read it again before setting",
            ));
        }
        let (settings, stored) = next;
        let (revision, _body, effective) = connector_policy_view(&settings, &url, stored);
        Ok(json!({"revision": revision, "effective": effective}))
    }
}
