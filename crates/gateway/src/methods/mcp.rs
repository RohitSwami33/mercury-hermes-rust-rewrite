//! `mcp.catalog` and the `mcp.servers.*` write verbs over the engine's
//! named-server store. HTTP servers only: a stdio server executes a
//! client-supplied command, which needs a trust design RPC does not have,
//! so stdio is refused explicitly rather than silently dropped.
//!
//! Error codes mirror upstream (`tui_gateway/methods_tools.py`): 4063 for a
//! rejected config, 4064 for an unknown server, 4090 for a duplicate name.
//! Credentials are sealed by the engine store exactly like the single
//! connector endpoint; summaries never carry token or header values.
//!
//! The `mcp.servers.oauth.*` verbs drive the engine's bounded in-memory
//! flow registry for a named store server. The gateway binds no callback
//! listener: `oauth.start` requires the client's own loopback
//! `client_redirect_uri` (the deployment assumption stock desktop clients
//! already follow), and `oauth.callback` is the code-exchange endpoint the
//! client calls with the redirect it captured. A successful callback
//! persists the access token as the server's single sealed store
//! credential; pending flows do not survive a restart.
//!
//! `reload.mcp` carries its own consent (`confirm`, `always` or a typed
//! `answer`) and is gated by the profile's `mcp_reload_confirm` setting. The
//! gateway holds no MCP connection between turns, so a reload reports what a
//! fresh handshake with each enabled server found and, for an idle session,
//! clears its pinned prompt so the next turn pins the current tools. Probing a
//! server, refreshing a session and saving the opt-out are what
//! `mcp.servers.test`, `session.context.refresh` and `config.set` do, so like
//! them they need the private profile client; any other caller is told which
//! servers connect on the next turn and nothing else happens.
use super::*;
use mercury_engine::{mcp_oauth, mcp_store, settings::McpToolFilter};
use std::collections::BTreeMap;

const STDIO_DEFERRED: &str = "stdio MCP servers are deferred: executing a command supplied over RPC needs a trust design; pass config.url for an HTTP server";

fn invalid_config(message: impl Into<String>) -> RpcError {
    RpcError::new(4063, "invalid_params", message)
}

fn not_found(name: &str) -> RpcError {
    RpcError::new(4064, "not_found", format!("server '{name}' not found"))
}

/// The summary row for one configured server. The legacy default server keeps
/// its shipped row shape byte-for-byte; named servers use the full contract
/// summary (still without any secret value).
pub(super) fn summary_row(server: &mcp_store::Server) -> Value {
    if server.name == mcp_store::DEFAULT_NAME {
        return json!({"name":mcp_store::DEFAULT_NAME,"transport":"http","url":server.url,
            "args":[],"env":[],"auth":server.auth(),"enabled":server.enabled,"source":"profile"});
    }
    json!({"name":server.name,"transport":"http","url":server.url,"command":Value::Null,
        "args":[],"env":[],"auth":server.auth(),"oauth_tokens_present":Value::Null,
        "enabled":server.enabled,"tools":Value::Null,"source":"config","plugin":Value::Null})
}

/// The cached status row for one configured server; never connects.
pub(super) fn status_row(server: &mcp_store::Server, profile_disabled: bool) -> Value {
    let disabled = profile_disabled || !server.enabled;
    let source = if server.name == mcp_store::DEFAULT_NAME { "profile" } else { "config" };
    json!({"name":server.name,"transport":"http","tools":0,"connected":false,
        "disabled":disabled,"status":if disabled {"disabled"} else {"configured"},
        "source":source,"plugin":Value::Null,"needs_auth":false})
}

/// Whether the entry currently stored under `name` is still the snapshot
/// an in-flight add just committed (same URL and same sealed token), so
/// its rollback may remove it. A same-named entry with a different URL
/// or token is a different server that happens to share the name.
pub(super) fn rollback_identity_matches(
    current: &[mcp_store::Server],
    name: &str,
    url: &str,
    token: Option<&str>,
) -> bool {
    current
        .iter()
        .any(|server| server.name == name && server.url == url && server.token.as_deref() == token)
}

/// Always empty: Mercury ships no curated MCP catalog, the honest answer
/// upstream kept for older clients after removing theirs.
pub(super) fn catalog() -> Value {
    json!({"servers":[]})
}

pub(super) async fn add(profile: Library, params: &Value) -> RpcResult {
    let _profile = optional_string(params, "profile")?;
    let name = mcp_store::validate_name(required_string(params, "name")?)
        .map_err(|error| invalid_config(error.to_string()))?;
    let preset = optional_string(params, "preset")?.unwrap_or_default().trim().to_owned();
    let config = params.get("config").cloned().unwrap_or(Value::Null);
    if !config.is_null() && !config.is_object() {
        return Err(invalid_config("config must be an object"));
    }
    let command = config["command"].as_str().unwrap_or_default().trim();
    let transport = config["transport"]
        .as_str()
        .or_else(|| config["type"].as_str())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !command.is_empty() || transport == "stdio" {
        return Err(invalid_config(STDIO_DEFERRED));
    }
    let url_raw = config["url"].as_str().unwrap_or_default().trim().to_owned();
    if url_raw.is_empty() {
        // The catalog is empty, so a preset alone can never resolve.
        if !preset.is_empty() {
            return Err(invalid_config(format!(
                "Unknown MCP preset: {preset}; pass config.url (stdio presets are deferred)"
            )));
        }
        return Err(invalid_config("config must specify an http 'url' (stdio servers are deferred)"));
    }
    let canonical = mercury_engine::connector::validated(&url_raw)
        .map_err(|error| invalid_config(error.to_string()))?
        .to_string();

    let mut headers = BTreeMap::new();
    if let Some(fields) = config["headers"].as_object() {
        for (header, value) in fields {
            let Some(value) = value.as_str() else {
                return Err(invalid_config("config.headers values must be strings"));
            };
            // Header names are case-insensitive; normalize to lowercase so
            // two spellings of one header cannot both persist.
            let lowered = header.to_ascii_lowercase();
            if headers.insert(lowered.clone(), value.to_owned()).is_some() {
                return Err(invalid_config(format!(
                    "duplicate header '{lowered}' (case-insensitive)"
                )));
            }
        }
    } else if !config["headers"].is_null() {
        return Err(invalid_config("config.headers must be an object"));
    }
    mcp_store::validate_new_headers(&headers).map_err(|error| invalid_config(error.to_string()))?;

    // A bearer credential travels sealed in the store, never as a plain
    // header value; a `${VAR}` template stays a template for connect time.
    // The scheme match is case-insensitive (`BEARER`, `Bearer`, ...). Any
    // other scheme (Basic, Token, ...) stays an Authorization header: the
    // store seals secret-named header values and connect unseals them
    // verbatim, while a token extracted here would be re-presented as
    // Bearer and silently change the wire scheme.
    let mut bearer = optional_string(params, "bearer_token")?.map(str::to_owned);
    if bearer.is_none()
        && let Some(value) = headers.get("authorization").cloned()
        && let Some((scheme, rest)) = value.split_once(' ')
    {
        let rest = rest.trim();
        if scheme.eq_ignore_ascii_case("bearer") && !rest.is_empty() && !rest.contains("${") {
            bearer = Some(rest.to_owned());
            headers.remove("authorization");
        }
    }
    // One credential only: an explicit bearer_token wins over any
    // Authorization header, whatever its scheme, so the wire never
    // carries two different principals for one server.
    if bearer.is_some() {
        headers.remove("authorization");
    }
    let bearer = bearer
        .map(|value| mcp_store::normalize_credential(&value).map_err(|e| invalid_config(e.to_string())))
        .transpose()?;

    let tools = match params.get("config").and_then(|config| config.get("tools")).filter(|tools| !tools.is_null()) {
        Some(tools) => Some(
            serde_json::from_value::<McpToolFilter>(tools.clone())
                .map_err(|error| invalid_config(format!("config.tools: {error}")))?,
        ),
        None => None,
    };

    let existing = blocking({
        let root = profile.root().to_owned();
        move || mercury_engine::connector::servers(&root)
    })
    .await?;
    if existing.iter().any(|server| server.name == name) {
        return Err(RpcError::new(4090, "already_exists", format!("server '{name}' already exists")));
    }

    let enabled = match &config["enabled"] {
        Value::Null => true,
        Value::Bool(enabled) => *enabled,
        _ => return Err(invalid_config("config.enabled must be a boolean")),
    };
    // Only the legacy default server has URL-scoped settings.
    let (named_tools, tools) = if name == mcp_store::DEFAULT_NAME { (None, tools) } else { (tools, None) };
    let entry = blocking({
        let profile = profile.clone();
        let name = name.clone();
        let canonical = canonical.clone();
        move || profile.with_profile_write(|root| {
            mercury_engine::connector::add_server_with_tools(root, &name, &canonical, headers, bearer.as_deref(), enabled, named_tools)
        })
    })
    .await
    .map_err(|error| {
        if error.message.contains("already exists") {
            RpcError::new(4090, "already_exists", error.message)
        } else {
            error
        }
    })?;

    if let Some(tools) = tools {
        // The filter is written through the locked settings path. If that
        // write fails after the store commit above, remove the just-added
        // entry again so the profile is not left half-configured.
        let write_tools = {
            let profile = profile.clone();
            let canonical = canonical.clone();
            move || ProfileSettings::set_mcp_server_tools(&profile, &canonical, tools)
        };
        if let Err(error) = blocking(write_tools).await {
            // Roll back only the entry this call just added: if it was
            // concurrently replaced (same name, different URL or token),
            // removing by name would delete someone else's server. The
            // read-check here is only a fast path; the engine re-checks
            // the snapshot identity (URL + sealed token) inside the store
            // lock as it deletes (`remove_server_matching`), so a replace
            // landing after this read still survives the rollback.
            let rollback = {
                let profile = profile.clone();
                let name = name.clone();
                let snapshot_url = entry.url.clone();
                let snapshot_token = entry.token.clone();
                move || profile.with_profile_write(|root| {
                    let current = mercury_engine::mcp_store::read(root)?;
                    if rollback_identity_matches(&current, &name, &snapshot_url, snapshot_token.as_deref()) {
                        mercury_engine::connector::remove_server_matching(
                            root,
                            &name,
                            &snapshot_url,
                            snapshot_token.as_deref(),
                        )
                    } else {
                        Ok(false)
                    }
                })
            };
            if let Err(rollback_error) = blocking(rollback).await {
                eprintln!(
                    "MCP server '{name}' rollback after a failed tools write failed: {}",
                    rollback_error.message
                );
            }
            return Err(error);
        }
    }
    Ok(json!({"ok":true,"name":name,"server":summary_row(&entry)}))
}

pub(super) async fn remove(profile: Library, params: &Value) -> RpcResult {
    let _profile = optional_string(params, "profile")?;
    let name = required_string(params, "name")?.trim().to_owned();
    if name.is_empty() {
        return Err(RpcError::invalid("name is required"));
    }
    // The engine decides under the store lock whether an entry was
    // actually removed (and clears a corrupt store as the repair path);
    // a false here — including a removal that lost a race — is a 4064,
    // never a fabricated success.
    let removed = blocking({
        let profile = profile.clone();
        let name = name.clone();
        move || profile.with_profile_write(|root| mercury_engine::connector::remove_server(root, &name))
    })
    .await?;
    if !removed {
        return Err(not_found(&name));
    }
    Ok(json!({"ok":true,"removed":true}))
}

pub(super) async fn set_api_key(profile: Library, params: &Value) -> RpcResult {
    let _profile = optional_string(params, "profile")?;
    let name = required_string(params, "name")?.trim().to_owned();
    if name.is_empty() {
        return Err(RpcError::invalid("name is required"));
    }
    let value = mcp_store::normalize_credential(required_string(params, "value")?)
        .map_err(|error| RpcError::invalid(error.to_string()))?;
    let env_var = match optional_string(params, "env_var")?.filter(|value| !value.trim().is_empty()) {
        Some(value) => mcp_store::validate_env_var(value).map_err(|error| RpcError::invalid(error.to_string()))?,
        None => mcp_store::env_var_for(&name),
    };
    let key_name = name.clone();
    // The engine re-checks existence under the store lock; a server that
    // vanished since any earlier look maps to the same 4064 as a name
    // that never existed.
    let entry = blocking(move || profile.with_profile_write(|root| {
        mercury_engine::connector::set_server_api_key(root, &key_name, &value)
    }))
        .await
        .map_err(|error| {
            if error.message.contains("not found") {
                not_found(&name)
            } else {
                error
            }
        })?;
    Ok(json!({"ok":true,"name":name,"env_var":env_var,"server":summary_row(&entry)}))
}

fn oauth_name(params: &Value) -> Result<String, RpcError> {
    let name = required_string(params, "name")?.trim().to_owned();
    if name.is_empty() {
        return Err(RpcError::invalid("name is required"));
    }
    Ok(name)
}

fn oauth_session(params: &Value) -> Result<String, RpcError> {
    let session_id = required_string(params, "session_id")?.trim().to_owned();
    if session_id.is_empty() {
        return Err(RpcError::invalid("session_id is required"));
    }
    Ok(session_id)
}

/// `mcp.servers.oauth.start`: begin a PKCE flow for a named store server and
/// return `{ok, session_id, auth_url, flow, expires_at}`. The client opens
/// `auth_url`, hosts the loopback `client_redirect_uri`, and relays the
/// captured redirect through `mcp.servers.oauth.callback`.
pub(super) async fn oauth_start(flows: std::sync::Arc<mcp_oauth::Flows>, root: PathBuf, params: &Value) -> RpcResult {
    let name = oauth_name(params)?;
    let redirect = optional_string(params, "client_redirect_uri")?.map(str::to_owned);
    // Re-authorizing a server that already has a credential (or is
    // disabled) requires an explicit JSON boolean `replace: true`.
    let replace = match params.get("replace") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(replace)) => *replace,
        Some(_) => return Err(invalid_config("replace must be a boolean")),
    };
    match flows.start(&root, &name, redirect.as_deref(), replace).await {
        Ok(started) => Ok(json!({"ok":true,"session_id":started.session_id,"auth_url":started.auth_url,
            "flow":"pkce","expires_at":started.expires_at})),
        Err(mcp_oauth::FlowError::ServerNotFound(_)) => Err(not_found(&name)),
        Err(error @ (mcp_oauth::FlowError::InProgress(_) | mcp_oauth::FlowError::TooMany)) => {
            Err(RpcError::new(4090, "already_exists", error.to_string()))
        }
        Err(error @ mcp_oauth::FlowError::CredentialClobber) => {
            Err(RpcError::new(4090, "already_exists", error.to_string()))
        }
        Err(mcp_oauth::FlowError::InvalidRedirect(message)) => Err(invalid_config(message)),
        // Discovery (and the registration it drives) failed upstream at the
        // provider: a server error, distinct from the 4001 client-error
        // fallback below.
        Err(mcp_oauth::FlowError::Discovery(message)) => Err(RpcError::internal(message)),
        Err(error) => Err(RpcError::unsupported(error.to_string())),
    }
}

/// `mcp.servers.oauth.poll`: report one flow's status in the stock wire
/// literals (`pending` / `approved` / `error`). Mercury does not probe for
/// tools here, so `tools` is always null; `mcp.servers.test` probes.
pub(super) async fn oauth_poll(flows: std::sync::Arc<mcp_oauth::Flows>, params: &Value) -> RpcResult {
    let name = oauth_name(params)?;
    let session_id = oauth_session(params)?;
    let snapshot = flows.poll(&session_id, &name);
    Ok(json!({"ok":true,"status":snapshot.status,"session_id":session_id,
        "name":name,"error_message":snapshot.error_message,"auth_url":snapshot.auth_url,
        "expires_at":snapshot.expires_at,"tools":Value::Null}))
}

/// `mcp.servers.oauth.callback`: relay a client-captured redirect (code,
/// state, optional provider error and issuer) into its flow. Refusals keep
/// the stock result shape — RPC success carrying `{ok:false, error_message}`
/// — and never echo a token or secret.
pub(super) async fn oauth_callback(
    flows: std::sync::Arc<mcp_oauth::Flows>,
    root: PathBuf,
    params: &Value,
) -> RpcResult {
    let _profile = optional_string(params, "profile")?;
    let name = oauth_name(params)?;
    let session_id = oauth_session(params)?;
    let relayed = |key: &str| -> Result<Option<String>, RpcError> {
        Ok(optional_string(params, key)?.filter(|value| !value.is_empty()).map(str::to_owned))
    };
    let code = relayed("code")?;
    let state = relayed("state")?;
    let provider_error = relayed("error")?;
    let iss = relayed("iss")?;
    match flows
        .callback(&root, &session_id, &name, code.as_deref(), state.as_deref(), provider_error.as_deref(), iss.as_deref())
        .await
    {
        Ok(()) => Ok(json!({"ok":true,"session_id":session_id})),
        // Upstream exchange/persist failures are server errors, distinct
        // from the stock ok:false shape client-side refusals keep.
        Err(error @ (mcp_oauth::FlowError::ExchangeFailed
        | mcp_oauth::FlowError::PersistFailed
        | mcp_oauth::FlowError::ServerChanged)) => Err(RpcError::internal(error.to_string())),
        Err(error) => Ok(json!({"ok":false,"error_message":error.to_string()})),
    }
}

/// `mcp.servers.oauth.cancel`: abandon one flow. Idempotent for finished
/// flows and never unpersists an authorized token.
pub(super) async fn oauth_cancel(flows: std::sync::Arc<mcp_oauth::Flows>, params: &Value) -> RpcResult {
    let _profile = optional_string(params, "profile")?;
    let name = oauth_name(params)?;
    let session_id = oauth_session(params)?;
    let outcome = flows.cancel(&session_id, &name);
    Ok(json!({"ok":outcome.ok,"status":outcome.status,"error_message":outcome.error_message}))
}

/// The consent a `reload.mcp` call carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReloadChoice {
    Once,
    Always,
    Cancel,
}

const RELOAD_PARAMS: [&str; 6] = ["session_id", "profile", "answer", "confirm", "always", "rev"];
const RELOAD_CONFIRM: &str = "Reloading MCP servers refreshes this conversation's tools, so the next message re-sends its full prompt. Reply `/reload mcp now` to proceed, or `/reload mcp always` to proceed and stop asking.";
const RELOAD_PROBE: std::time::Duration = std::time::Duration::from_secs(20);

/// Read the consent once, where the call enters: the word typed after
/// `/reload mcp` and the `always` and `confirm` flags. A typed refusal wins
/// over a flag sent with it. The words are upstream's
/// (`approval.inputs.confirm_*`), plus `now`, that command's own "once".
pub(super) fn reload_choice(params: &Value) -> Result<Option<ReloadChoice>, RpcError> {
    let fields = params.as_object().ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if let Some(unknown) = fields.keys().find(|key| !RELOAD_PARAMS.contains(&key.as_str())) {
        return Err(RpcError::invalid(format!("reload.mcp does not take '{unknown}'")));
    }
    let answer = fields.get("answer").and_then(Value::as_str).unwrap_or_default().trim().to_lowercase();
    let typed = match answer.as_str() {
        "now" | "approve" | "approve once" | "once" | "yes" | "y" | "ok" | "confirm" => Some(ReloadChoice::Once),
        "always" | "always approve" | "remember" => Some(ReloadChoice::Always),
        "cancel" | "nevermind" | "no" | "n" | "deny" => Some(ReloadChoice::Cancel),
        _ => None,
    };
    let flag = |name: &str| fields.get(name) == Some(&Value::Bool(true));
    // A typed refusal wins over any flag sent with it. Otherwise the widest consent given counts.
    Ok(match typed {
        Some(ReloadChoice::Cancel) => typed,
        _ if flag("always") || typed == Some(ReloadChoice::Always) => Some(ReloadChoice::Always),
        _ if flag("confirm") => Some(ReloadChoice::Once),
        _ => typed,
    })
}

fn reload_cancelled() -> Value {
    json!({"status":"cancelled","message":"MCP reload cancelled. MCP tools are unchanged."})
}

/// One server's row in a reload report. `ready` and `failed` are what a fresh
/// handshake found; a plugin's server is not probed by name, so it is
/// `next_turn`: it connects through the plugin runtime when a turn starts.
fn reload_row(name: &str, source: &str, status: &str, tools: Option<usize>) -> Value {
    json!({"name":name,"source":source,"status":status,"tools":tools})
}

async fn reload_probe(root: &Path, server: &mcp_store::Server, profile_disabled: bool, private: bool) -> Value {
    let source = if server.name == mcp_store::DEFAULT_NAME { "profile" } else { "config" };
    if profile_disabled || !server.enabled {
        return reload_row(&server.name, source, "disabled", None);
    }
    if !private {
        return reload_row(&server.name, source, "next_turn", None);
    }
    match tokio::time::timeout(RELOAD_PROBE, mercury_engine::connector::probe_named(root, &server.name)).await {
        Ok(Ok(tools)) => reload_row(&server.name, source, "ready", Some(tools.len())),
        // The cause stays in the gateway log: an anyhow chain embeds the server URL.
        Ok(Err(error)) => {
            eprintln!("MCP server '{}' did not reload: {error:#}", server.name);
            reload_row(&server.name, source, "failed", None)
        }
        Err(_) => reload_row(&server.name, source, "failed", None),
    }
}

/// The report rows for every configured server, or `None` when the caller left
/// while the enabled ones were being contacted.
async fn reload_servers(
    root: &Path,
    stored: &[mcp_store::Server],
    settings: &ProfileSettings,
    records: &[(plugins::Installed, plugins::ProvenanceStatus)],
    peer: &Peer,
) -> Option<Vec<Value>> {
    let profile_disabled = !settings.connect_profile_mcp();
    let probes = futures_util::future::join_all(stored.iter().map(|server| reload_probe(root, server, profile_disabled, peer.local_native)));
    let mut servers = tokio::select! {
        biased;
        () = peer.stop.cancelled() => return None,
        servers = probes => servers,
    };
    for (plugin, provenance) in records {
        let enabled = settings.mcp_tools && plugin.enabled && provenance.state == plugins::ProvenanceState::Trusted;
        servers.extend(plugin.servers.iter().filter(|kind| *kind != "python").map(|server| {
            let mut row = reload_row(server, "plugin", if enabled { "next_turn" } else { "disabled" }, None);
            row["plugin"] = json!(plugin.name);
            row
        }));
    }
    Some(servers)
}

impl Shared {
    /// `reload.mcp {session_id?, confirm?, always?, answer?}`. Nothing is
    /// connected, cleared or saved for a cancel, a missing consent, or a
    /// caller that leaves while the servers are being probed.
    pub(super) async fn reload_mcp(self: &Arc<Self>, root: PathBuf, params: &Value, peer: &Peer) -> RpcResult {
        let choice = reload_choice(params)?;
        if choice == Some(ReloadChoice::Cancel) {
            return Ok(reload_cancelled());
        }
        let session_id = optional_string(params, "session_id")?.map(str::trim).filter(|id| !id.is_empty());
        if session_id.is_some() {
            self.attached(params, peer).await?;
        }
        let (stored, settings, records) = blocking({
            let root = root.clone();
            move || Ok((mercury_engine::connector::servers(&root)?, ProfileSettings::load(&root)?, plugin_records(&root)?))
        }).await?;
        if choice.is_none() && settings.mcp_reload_confirm {
            return Ok(json!({"status":"confirm_required","message":RELOAD_CONFIRM}));
        }

        let Some(servers) = reload_servers(&root, &stored, &settings, &records, peer).await else {
            return Ok(reload_cancelled());
        };
        let named = |status: &str| -> Vec<Value> {
            servers.iter().filter(|row| row["status"] == status).map(|row| row["name"].clone()).collect()
        };
        let (ready, unavailable) = (named("ready"), named("failed"));
        let session = match session_id {
            Some(_) => self.reload_session(params, peer).await?,
            None => Value::Null,
        };
        let opted_out = choice == Some(ReloadChoice::Always) && self.save_reload_opt_out(root, peer).await;
        let status = if ready.is_empty() && !unavailable.is_empty() { "unavailable" } else { "reloaded" };
        let mut result = json!({"status":status,"live_reload":false,"servers":servers,"ready":ready,
            "unavailable":unavailable,"session":session,"message":reload_message(&session, choice, opted_out)});
        if choice == Some(ReloadChoice::Always) {
            result["opted_out"] = json!(opted_out);
        }
        Ok(result)
    }

    /// What a consented reload did for the caller's conversation: `applied`
    /// once its pinned prompt is cleared, `unchanged` when there was nothing
    /// to clear, `busy` while a turn runs.
    async fn reload_session(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if !peer.local_native {
            return Ok(json!("private_client_required"));
        }
        match self.refresh_session_context(params, peer).await {
            Ok(refreshed) if refreshed["cleared"] == true => Ok(json!("applied")),
            Ok(_) => Ok(json!("unchanged")),
            Err(error) if error.data["reason"] == "session_busy" => Ok(json!("busy")),
            Err(error) if error.data["reason"] == "session_archived" => Ok(json!("unchanged")),
            Err(error) => Err(error),
        }
    }

    /// Save `mcp_reload_confirm: false` for an `always` consent. Like
    /// `config.set`, that takes the private profile client, and a governed
    /// member needs the right to change configuration. True only once the
    /// setting is on disk.
    pub(super) async fn save_reload_opt_out(&self, root: PathBuf, peer: &Peer) -> bool {
        if !peer.local_native {
            return false;
        }
        if let Some(actor) = &peer.member
            && self.authorize_member_rpc(actor, "config.set", &json!({"key":"mcp_reload_confirm","value":false})).is_err()
        {
            return false;
        }
        let saved = tokio::task::spawn_blocking(move || {
            let changes = json!({"mcp_reload_confirm": false});
            ProfileSettings::update(&root, changes.as_object().expect("the change is an object"))
        }).await;
        match saved {
            Ok(Ok(settings)) => !settings.mcp_reload_confirm,
            Ok(Err(error)) => {
                eprintln!("could not save mcp_reload_confirm: {error:#}");
                false
            }
            Err(_) => false,
        }
    }
}

/// What the caller is told the reload changed. Mercury connects MCP servers
/// when a turn starts, so there is no live connection to swap: a conversation
/// sees a changed tool list once its pinned prompt is cleared.
fn reload_message(session: &Value, choice: Option<ReloadChoice>, opted_out: bool) -> String {
    let applies = match session.as_str() {
        Some("applied") => "This conversation pins the current MCP tools on its next message.",
        Some("busy") => "This conversation is busy and keeps its tools. Reload again when the response finishes.",
        Some("private_client_required") => "MCP servers connect when a turn starts. Refreshing this conversation's tools needs the private profile client.",
        Some(_) => "This conversation reads the current MCP tools on its next message.",
        None => "MCP servers connect when a turn starts. A conversation keeps its pinned tools until it is reloaded by session.",
    };
    let preference = match (choice, opted_out) {
        (Some(ReloadChoice::Always), true) => " Future reloads run without confirmation; set mcp_reload_confirm to true to be asked again.",
        (Some(ReloadChoice::Always), false) => " That preference could not be saved, so the next reload asks again.",
        _ => "",
    };
    format!("{applies}{preference}")
}
