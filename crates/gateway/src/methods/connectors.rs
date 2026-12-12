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

fn connector_fetched_at() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn connector_not_found(slug: &str) -> RpcError {
    RpcError::new(4064, "not_found", format!("connector '{slug}' not found"))
}

/// The profile connector substrates Mercury actually holds, loaded once per
/// read: the profile HTTP MCP endpoint summary, profile settings, and the
/// installed-plugin records (whose non-python servers are MCP connectors).
/// Never carries a credential value, only the endpoint summary's
/// `has_token` fact.
struct ConnectorSnapshot {
    summary: mercury_engine::connector::Summary,
    settings: ProfileSettings,
    records: Vec<(plugins::Installed, plugins::ProvenanceStatus)>,
}

impl ConnectorSnapshot {
    async fn load(root: PathBuf) -> Result<Self, RpcError> {
        blocking(move || {
            Ok(Self {
                summary: mercury_engine::connector::summary(&root)?,
                settings: ProfileSettings::load(&root)?,
                records: plugin_records(&root)?,
            })
        })
        .await
    }

    fn mcp_filter(&self) -> Option<&mercury_engine::settings::McpToolFilter> {
        if self.summary.url.is_empty() {
            return None;
        }
        self.settings
            .mcp_server_settings
            .get(&self.summary.url)
            .map(|server| &server.tools)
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

fn connector_empty_tools(slug: &str, etag_seed: &[&str], stale: bool) -> Value {
    json!({
        "connector": slug,
        "toolkit_version": "",
        "etag": connector_digest(etag_seed),
        "fetched_at": connector_fetched_at(),
        "source": "cache",
        "stale": stale,
        "tools": [],
    })
}

impl Shared {
    /// `connectors.catalog`: the connector kinds this gateway can actually
    /// serve — the profile HTTP MCP endpoint, each installed plugin's MCP
    /// servers, and (for the private profile client only, like
    /// `telegram.status` and `messaging.profile.settings`) the native
    /// Telegram connector and the messaging platforms registered here.
    /// Mercury holds no hosted-app connector substrate, so no hosted slug
    /// is ever listed.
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
            "category": "mcp", "logo_url": Value::Null}));
        for (plugin, server) in snapshot.plugin_servers() {
            push(json!({"slug": server, "name": server,
                "description": format!("MCP server provided by plugin '{}'", plugin.name),
                "category": "plugin", "logo_url": Value::Null, "plugin": plugin.name}));
        }
        if peer.local_native {
            push(json!({"slug": "telegram", "name": "Telegram",
                "description": "Telegram bot connector served by the native Telegram host",
                "category": "messaging", "logo_url": Value::Null}));
            // Stock messaging platforms are servable kinds even before a
            // connection is configured; configured custom connections add
            // their platform. Both come from the messaging host itself.
            let mut platforms: Vec<String> = self
                .messaging
                .stock_methods()
                .filter_map(|method| {
                    let platform = method.strip_prefix("messaging.profile.")?.rsplit_once('.')?.0;
                    (method.ends_with(".list")).then(|| platform.to_owned())
                })
                .collect();
            for connection in self.messaging.settings().await.map_err(RpcError::internal)? {
                if !platforms.contains(&connection.platform) {
                    platforms.push(connection.platform);
                }
            }
            for platform in platforms {
                push(json!({"slug": platform, "name": platform,
                    "description": "Messaging connector platform Mercury can serve",
                    "category": "messaging", "logo_url": Value::Null}));
            }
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
    /// own status methods; members see the MCP-family rows only.
    pub(super) async fn connectors_list(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        connector_params(params, &["profile", "owner"], "connectors.list")?;
        connector_list_owner(params)?;
        let root = self.library.root().to_owned();
        let snapshot = ConnectorSnapshot::load(root.clone()).await?;
        let mut rows: Vec<Value> = Vec::new();
        if !snapshot.summary.url.is_empty() {
            let enabled = snapshot.settings.connect_profile_mcp();
            let disabled_tools: Vec<String> = match snapshot.mcp_filter() {
                // An allowlist filter hides every tool it does not name;
                // which tools those are is the server's list, not ours.
                Some(filter) if filter.include.is_none() => filter.exclude.clone(),
                _ => Vec::new(),
            };
            rows.push(json!({
                "connector": "mcp",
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
        for (plugin, provenance) in &snapshot.records {
            let enabled = plugin.enabled && provenance.state == plugins::ProvenanceState::Trusted;
            for server in plugin.servers.iter().filter(|server| *server != "python") {
                rows.push(json!({
                    "connector": server,
                    "enabled": enabled,
                    "connected": false,
                    "connection_status": if enabled { "configured" } else { "disabled" },
                    "status_reason": Value::Null,
                    "gateway_disabled_tools": [],
                    "transport": "plugin",
                    "source": "plugin",
                    "plugin": plugin.name,
                    "needs_auth": false,
                }));
            }
        }
        if peer.local_native {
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
                rows.push(json!({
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
            let status = self
                .messaging
                .status(&self.profile_id)
                .await
                .map_err(RpcError::internal)?;
            if let Some(connections) = status["connections"].as_array() {
                for connection in connections {
                    let name = connection["name"].as_str().unwrap_or_default();
                    if rows.iter().any(|row| row["connector"] == name) {
                        continue;
                    }
                    let health = connection["health"].as_str().unwrap_or_default();
                    rows.push(json!({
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
        Ok(json!({"available": true, "connectors": rows}))
    }

    /// `connectors.tools`: the tools one configured connector exposes.
    /// The profile MCP endpoint is the only connector Mercury can ask:
    /// listing its tools is a real handshake (the `mcp.servers.test`
    /// probe), so it stays behind the private profile client — a member
    /// read never presents the stored credential to trigger it. Mercury
    /// holds no tool registration at rest for plugin servers (they
    /// connect per turn through the plugin runtime and cannot be probed
    /// by name), and chat connectors expose no tools, so those report an
    /// empty list rather than an invented one. `refresh` is accepted for
    /// contract shape; with no cache held, every MCP answer is fresh.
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
        let root = self.library.root().to_owned();
        let snapshot = ConnectorSnapshot::load(root.clone()).await?;
        if slug == "mcp" {
            if snapshot.summary.url.is_empty() {
                return Err(connector_not_found(&slug));
            }
            let filter = snapshot.mcp_filter();
            let etag_seed = [
                slug.clone(),
                snapshot.summary.url.clone(),
                filter.and_then(|filter| filter.include.clone()).unwrap_or_default().join(","),
                filter.map(|filter| filter.exclude.join(",")).unwrap_or_default(),
            ];
            if !snapshot.settings.connect_profile_mcp() {
                // A disabled connector exposes no tools and is not probed.
                return Ok(connector_empty_tools(&slug, &etag_seed.iter().map(String::as_str).collect::<Vec<_>>(), true));
            }
            if !peer.local_native {
                return Err(RpcError::new(
                    4403,
                    "permission_denied",
                    "Probing a connector requires the private profile client",
                ));
            }
            // Static failure text, as `mcp.servers.test`: transport errors
            // embed the connector URL.
            let probed = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                mercury_engine::connector::probe(&root),
            )
            .await;
            let tools = match probed {
                Ok(Ok(tools)) => tools,
                _ => return Err(RpcError::internal("MCP server did not answer the probe handshake")),
            };
            let no_auth = !snapshot.summary.has_token;
            let rows: Vec<Value> = tools
                .iter()
                .map(|tool| {
                    json!({
                        "slug": "mcp",
                        "name": tool["name"].as_str().unwrap_or_default(),
                        "description": tool["description"].as_str().unwrap_or_default(),
                        "facet": "unclassified",
                        "hints": [],
                        "categories": [],
                        "no_auth": no_auth,
                        "deprecated": false,
                    })
                })
                .collect();
            return Ok(json!({
                "connector": "mcp",
                "toolkit_version": "",
                "etag": connector_digest(&etag_seed.iter().map(String::as_str).collect::<Vec<_>>()),
                "fetched_at": connector_fetched_at(),
                "source": "network",
                "stale": false,
                "tools": rows,
            }));
        }
        if let Some((plugin, _)) = snapshot
            .records
            .iter()
            .find(|(plugin, _)| plugin.servers.iter().any(|server| server == &slug))
        {
            return Ok(connector_empty_tools(&slug, &[&slug, &plugin.name], true));
        }
        if peer.local_native {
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
            let connections = self.messaging.settings().await.map_err(RpcError::internal)?;
            if connections.iter().any(|connection| connection.name == slug) {
                return Ok(connector_empty_tools(&slug, &[&slug], false));
            }
        }
        Err(connector_not_found(&slug))
    }

    /// `connectors.policy.get`: the connector routing policy Mercury
    /// actually applies, read from the loaded profile settings — the
    /// `mcp_tools` gate and the per-endpoint tool filter
    /// (`connect_profile_mcp` and `McpToolFilter::allows` are the engine
    /// rules this mirrors). Mercury has no organization or role layers,
    /// so the single layer is the profile (member) layer; its revision
    /// is a digest of the effective body, and `issued_at_ms` is when this
    /// effective policy was read. Nothing here is a stored policy
    /// document: with no settings file the engine defaults apply and are
    /// reported as the effective policy they are.
    pub(super) async fn connectors_policy_get(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        connector_params(params, &["profile"], "connectors.policy.get")?;
        let _ = peer;
        let snapshot = ConnectorSnapshot::load(self.library.root().to_path_buf()).await?;
        let filter = snapshot.mcp_filter();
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
        let body = if !snapshot.settings.connect_profile_mcp() {
            json!({"mode": "deny-all"})
        } else if let Some(filter) = filter.filter(|filter| filter.include.is_some()) {
            let mut body = json!({
                "mode": "allow",
                "connectors": ["mcp"],
                "tools": {"mcp": filter.include.as_ref().unwrap()},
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
        let revision = connector_digest(&[&serde_json::to_string(&body).unwrap_or_default()]);
        let mut effective = body.clone();
        effective["version"] = json!(1);
        effective["revision"] = json!(revision);
        effective["issued_at_ms"] = json!(chrono::Utc::now().timestamp_millis());
        Ok(json!({
            "layers": [{"kind": "member", "revision": revision, "body": body}],
            "effective": effective,
        }))
    }
}
