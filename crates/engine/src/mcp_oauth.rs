//! MCP OAuth 2.1 for plugin servers that require sign-in (tools/mcp_oauth.py):
//! protected-resource and authorization-server discovery, dynamic client
//! registration, an authorization-code + PKCE browser sign-in with a loopback
//! callback, and refresh. Tokens live beside the plugin's data (0600).
//!
//! [`Flows`] is the gateway-facing half of the same flow for named servers in
//! the profile store: `start` discovers the provider for the named server's
//! URL, dynamically registers a client, and returns the authorization URL;
//! `callback` (the stock client's relay of its own loopback redirect — the
//! gateway binds no callback listener) exchanges the code and persists the
//! access token as the named server's one sealed store credential. Flow
//! state (PKCE verifier, client secret, expected state) is bounded in-memory
//! state only: at most [`MAX_PENDING_FLOWS`] pending flows, retained until
//! expiry ([`FLOW_TTL_SECONDS`]), single-use, and lost on restart — a restart
//! mid-flow means starting again. The refreshed grant's refresh token is not
//! retained for named servers (the store holds exactly one credential, the
//! access token), so re-authorization is how an expired grant is replaced.
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::{io::{Read, Write}, net::TcpListener, path::{Path, PathBuf}, time::Duration};

fn client() -> Result<Client> {
    Ok(Client::builder().timeout(Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION"))).build()?)
}
fn now() -> i64 { chrono::Utc::now().timestamp() }
pub fn random(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf).expect("system RNG");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}
pub fn s256(v: &str) -> String { base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, v.as_bytes())) }
fn https(url: &str) -> Result<Url> {
    let url = Url::parse(url).context("Invalid OAuth URL")?;
    ensure!(url.scheme() == "https" || matches!(url.host_str(), Some("127.0.0.1" | "localhost")), "OAuth endpoints must use HTTPS");
    Ok(url)
}

pub(crate) fn token_path(data: &Path, server: &str) -> PathBuf {
    let safe: String = server.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    data.join(format!("oauth-{safe}.json"))
}
fn save(path: &Path, state: &Value) -> Result<()> {
    let dir = path.parent().context("No data directory")?;
    std::fs::create_dir_all(dir)?;
    let temp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o600))?; }
    std::io::Write::write_all(&mut temp.as_file(), crate::secret::seal(dir, &serde_json::to_string(state)?)?.as_bytes())?;
    temp.persist(path)?;
    Ok(())
}

/// Authorization-server metadata for an MCP server URL (RFC 9728 → RFC 8414).
async fn discover(client: &Client, server: &Url) -> Result<Value> {
    let origin = server.origin().ascii_serialization();
    let path = server.path().trim_end_matches('/');
    let mut issuer = origin.clone();
    for candidate in [format!("{origin}/.well-known/oauth-protected-resource{path}"), format!("{origin}/.well-known/oauth-protected-resource")] {
        if let Ok(r) = client.get(&candidate).send().await && r.status().is_success() && let Ok(meta) = r.json::<Value>().await
            && let Some(first) = meta["authorization_servers"].as_array().and_then(|a| a.first()).and_then(Value::as_str) { issuer = first.trim_end_matches('/').to_owned(); break; }
    }
    let base = https(&issuer)?;
    let (o, p) = (base.origin().ascii_serialization(), base.path().trim_end_matches('/').to_owned());
    for candidate in [format!("{o}/.well-known/oauth-authorization-server{p}"), format!("{o}/.well-known/openid-configuration{p}"), format!("{issuer}/.well-known/openid-configuration")] {
        if let Ok(r) = client.get(&candidate).send().await && r.status().is_success() && let Ok(meta) = r.json::<Value>().await && meta["token_endpoint"].is_string() { return Ok(meta); }
    }
    // Legacy servers: endpoints at the server's own origin.
    Ok(json!({"authorization_endpoint": format!("{origin}/authorize"), "token_endpoint": format!("{origin}/token"), "registration_endpoint": format!("{origin}/register")}))
}

/// Dynamically register a public client for `redirect`; returns the client
/// id and any client secret the provider issued (held in memory by the
/// caller, never persisted beside the plugin grant or echoed).
async fn register_client(client: &Client, meta: &Value, redirect: &str) -> Result<(String, Option<String>)> {
    let registration = meta["registration_endpoint"].as_str().context("This server does not allow app registration (no registration_endpoint)")?;
    let registered: Value = client.post(https(registration)?.as_str()).json(&json!({"client_name":"Mercury","redirect_uris":[redirect],
        "grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"})).send().await?
        .error_for_status().context("Client registration was refused")?.json().await?;
    let client_id = registered["client_id"].as_str().context("Registration returned no client_id")?.to_owned();
    let secret = registered["client_secret"].as_str().filter(|v| !v.is_empty()).map(str::to_owned);
    Ok((client_id, secret))
}

fn authorization_url(meta: &Value, client_id: &str, redirect: &str, verifier: &str, state: &str, resource: &str) -> Result<Url> {
    let mut authorize = https(meta["authorization_endpoint"].as_str().context("No authorization endpoint")?)?;
    authorize.query_pairs_mut().append_pair("response_type", "code").append_pair("client_id", client_id).append_pair("redirect_uri", redirect)
        .append_pair("code_challenge", &s256(verifier)).append_pair("code_challenge_method", "S256").append_pair("state", state).append_pair("resource", resource);
    if let Some(scopes) = meta["scopes_supported"].as_array().filter(|s| !s.is_empty()) {
        authorize.query_pairs_mut().append_pair("scope", &scopes.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "));
    }
    Ok(authorize)
}

/// Accept only plain-http loopback redirect URIs (RFC 8252), mirroring the
/// stock validation: normalized to `http://<host>:<port><path or /callback>`
/// with any userinfo, query, or fragment dropped.
fn validated_client_redirect(uri: &str) -> std::result::Result<String, FlowError> {
    let invalid = || FlowError::InvalidRedirect(
        "client_redirect_uri must be a loopback http URL like http://127.0.0.1:<port>/callback".to_owned());
    let parsed = Url::parse(uri.trim()).map_err(|_| invalid())?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if parsed.scheme() != "http" || !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1")
        || parsed.port().is_none() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid());
    }
    let path = if parsed.path().is_empty() { "/callback" } else { parsed.path() };
    let host = if host.contains(':') { format!("[{host}]") } else { host };
    Ok(format!("http://{host}:{}{path}", parsed.port().unwrap()))
}

/// Browser sign-in for one server. Blocks until the callback arrives (5 min) or fails.
pub async fn sign_in(data: &Path, server: &str, url: &str, open: impl Fn(&str)) -> Result<()> {
    let client = client()?;
    let server_url = https(url)?;
    let meta = discover(&client, &server_url).await?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr()?.port());
    let (client_id, _client_secret) = register_client(&client, &meta, &redirect).await?;
    let (verifier, state) = (random(32), random(16));
    let authorize = authorization_url(&meta, &client_id, &redirect, &verifier, &state, server_url.as_str())?;
    open(authorize.as_str());
    let expected = state.clone();
    let code = tokio::task::spawn_blocking(move || wait_for_code(listener, &expected)).await??;
    let token_endpoint = https(meta["token_endpoint"].as_str().context("No token endpoint")?)?;
    let tokens: Value = client.post(token_endpoint.as_str()).form(&[("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", redirect.as_str()),
        ("client_id", client_id.as_str()), ("code_verifier", verifier.as_str()), ("resource", server_url.as_str())]).send().await?.error_for_status().context("Token exchange failed")?.json().await?;
    let access = tokens["access_token"].as_str().context("No access token")?;
    let path = token_path(data, server);
    std::fs::create_dir_all(data)?;
    let _authorization = lock_authorization(&path).await?;
    save(&path, &json!({"access_token":access,"refresh_token":tokens["refresh_token"],"expires_at":now() + tokens["expires_in"].as_i64().unwrap_or(3600),
        "authorization_id":random(24),"client_id":client_id,"token_endpoint":token_endpoint.as_str(),"resource":server_url.as_str()}))
}

/// How long a named-server flow stays usable, matching the stock session TTL.
pub const FLOW_TTL_SECONDS: i64 = 900;
/// Pending flows are capped like the stock session registry.
const MAX_PENDING_FLOWS: usize = 12;
/// Terminal flows retained for polling are bounded too.
const MAX_RETAINED_FLOWS: usize = 64;

/// A refusal from a [`Flows`] operation. Messages are static or carry only
/// caller-supplied names and provider error codes — never a token, client
/// secret, or PKCE verifier.
#[derive(Debug)]
pub enum FlowError {
    ServerNotFound(String),
    InvalidRedirect(String),
    Discovery(String),
    InProgress(String),
    TooMany,
    SessionNotFound,
    ServerMismatch,
    Expired,
    StateMismatch,
    AlreadyReceived,
    Ended,
    ProviderError(String),
    ExchangeFailed,
    PersistFailed,
}

impl std::fmt::Display for FlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowError::ServerNotFound(name) => write!(f, "server '{name}' not found"),
            FlowError::InvalidRedirect(message) => write!(f, "{message}"),
            FlowError::Discovery(message) => write!(f, "{message}"),
            FlowError::InProgress(message) => write!(f, "{message}"),
            FlowError::TooMany => write!(f, "Too many MCP OAuth flows are already in progress"),
            FlowError::SessionNotFound => write!(f, "OAuth session not found or expired"),
            FlowError::ServerMismatch => write!(f, "server name mismatch for session"),
            FlowError::Expired => write!(f, "OAuth session expired"),
            FlowError::StateMismatch => write!(f, "OAuth callback state mismatch"),
            FlowError::AlreadyReceived => write!(f, "OAuth callback already received"),
            FlowError::Ended => write!(f, "OAuth flow already ended"),
            FlowError::ProviderError(message) => write!(f, "{message}"),
            FlowError::ExchangeFailed => write!(f, "OAuth token exchange failed"),
            FlowError::PersistFailed => write!(f, "OAuth token could not be saved to the MCP server store"),
        }
    }
}

impl std::error::Error for FlowError {}

/// The handle returned by [`Flows::start`]: the flow id the client polls and
/// relays the callback with, the authorization URL to open, and the expiry.
#[derive(Debug)]
pub struct StartedFlow {
    pub session_id: String,
    pub auth_url: String,
    pub expires_at: i64,
}

/// One poll snapshot. `status` uses the stock wire literals: `pending`,
/// `approved`, or `error` (a failed, cancelled, or expired flow).
#[derive(Debug)]
pub struct FlowSnapshot {
    pub status: &'static str,
    pub error_message: Option<String>,
    pub auth_url: Option<String>,
    pub expires_at: Option<i64>,
}

/// The outcome of [`Flows::cancel`], mirroring the stock result shape.
#[derive(Debug)]
pub struct CancelOutcome {
    pub ok: bool,
    pub status: Option<&'static str>,
    pub error_message: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlowStatus {
    Pending,
    Authorized,
    Failed,
}

struct PendingFlow {
    server_name: String,
    resource: String,
    client_id: String,
    client_secret: Option<String>,
    token_endpoint: String,
    redirect_uri: String,
    verifier: String,
    expected_state: String,
    auth_url: String,
    expires_at: i64,
    status: FlowStatus,
    error: Option<String>,
    consumed: bool,
}

impl PendingFlow {
    fn clear_secrets(&mut self) {
        self.verifier.clear();
        self.client_secret = None;
        self.expected_state.clear();
    }

    fn fail(&mut self, message: String) {
        self.status = FlowStatus::Failed;
        self.error = Some(message);
        self.clear_secrets();
    }

    fn expired(&self, now: i64) -> bool {
        self.status == FlowStatus::Pending && now >= self.expires_at
    }
}

/// Bounded in-memory registry of named-server OAuth flows. See the module
/// docs: flows expire, are single-use, and do not survive a restart.
#[derive(Default)]
pub struct Flows {
    flows: std::sync::Mutex<std::collections::HashMap<String, PendingFlow>>,
}

impl std::fmt::Debug for Flows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flows").finish_non_exhaustive()
    }
}

impl Flows {
    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, PendingFlow>> {
        self.flows.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Drop flows past expiry and, once the retained cap is reached, the
    /// oldest terminal flows. Called on start, like the stock registry.
    fn purge(&self, now: i64) {
        let mut flows = self.lock();
        flows.retain(|_, flow| flow.expires_at > now);
        while flows.len() >= MAX_RETAINED_FLOWS {
            let Some(oldest) = flows
                .iter()
                .filter(|(_, flow)| flow.status != FlowStatus::Pending)
                .min_by_key(|(_, flow)| flow.expires_at)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            flows.remove(&oldest);
        }
    }

    fn check_capacity(&self, server_name: &str, now: i64) -> std::result::Result<(), FlowError> {
        let flows = self.lock();
        let mut pending = 0;
        for flow in flows.values() {
            if flow.status == FlowStatus::Pending && !flow.expired(now) {
                pending += 1;
                if flow.server_name == server_name {
                    return Err(FlowError::InProgress(format!(
                        "MCP OAuth for '{server_name}' is already in progress"
                    )));
                }
            }
        }
        if pending >= MAX_PENDING_FLOWS {
            return Err(FlowError::TooMany);
        }
        Ok(())
    }
}

impl Flows {
    /// Begin a flow for the named server `name` in the profile store under
    /// `root`. `client_redirect_uri` is required: the gateway binds no
    /// callback listener, so the client hosts its own loopback redirect and
    /// relays the result through [`Flows::callback`].
    pub async fn start(
        &self,
        root: &Path,
        name: &str,
        client_redirect_uri: Option<&str>,
    ) -> std::result::Result<StartedFlow, FlowError> {
        self.start_at(root, name, client_redirect_uri, now()).await
    }

    async fn start_at(
        &self,
        root: &Path,
        name: &str,
        client_redirect_uri: Option<&str>,
        now: i64,
    ) -> std::result::Result<StartedFlow, FlowError> {
        let server = crate::connector::server(root, name)
            .map_err(|error| FlowError::Discovery(error.to_string()))?
            .ok_or_else(|| FlowError::ServerNotFound(name.to_owned()))?;
        let redirect = match client_redirect_uri {
            Some(uri) => validated_client_redirect(uri)?,
            None => {
                return Err(FlowError::InvalidRedirect(
                    "client_redirect_uri is required: host a loopback redirect in the client \
                     and relay it with mcp.servers.oauth.callback"
                        .to_owned(),
                ));
            }
        };
        self.purge(now);
        self.check_capacity(name, now)?;
        let http = client().map_err(|error| FlowError::Discovery(error.to_string()))?;
        let server_url = https(&server.url).map_err(|error| FlowError::Discovery(error.to_string()))?;
        let meta = discover(&http, &server_url)
            .await
            .map_err(|error| FlowError::Discovery(error.to_string()))?;
        let token_endpoint = meta["token_endpoint"]
            .as_str()
            .filter(|endpoint| https(endpoint).is_ok())
            .map(str::to_owned)
            .context("No token endpoint")
            .map_err(|error: anyhow::Error| FlowError::Discovery(error.to_string()))?;
        let (client_id, client_secret) = register_client(&http, &meta, &redirect)
            .await
            .map_err(|error| FlowError::Discovery(error.to_string()))?;
        let (verifier, state) = (random(32), random(32));
        let auth_url = authorization_url(&meta, &client_id, &redirect, &verifier, &state, server_url.as_str())
            .map(|url| url.to_string())
            .map_err(|error| FlowError::Discovery(error.to_string()))?;
        self.check_capacity(name, now)?;
        let session_id = random(24);
        let expires_at = now + FLOW_TTL_SECONDS;
        self.lock().insert(
            session_id.clone(),
            PendingFlow {
                server_name: name.to_owned(),
                resource: server_url.to_string(),
                client_id,
                client_secret,
                token_endpoint,
                redirect_uri: redirect,
                verifier,
                expected_state: state,
                auth_url: auth_url.clone(),
                expires_at,
                status: FlowStatus::Pending,
                error: None,
                consumed: false,
            },
        );
        Ok(StartedFlow { session_id, auth_url, expires_at })
    }

    /// Snapshot one flow. Unknown, mismatched, and expired sessions report
    /// the stock `error` status with a distinguishing message.
    pub fn poll(&self, session_id: &str, name: &str) -> FlowSnapshot {
        self.poll_at(session_id, name, now())
    }

    fn poll_at(&self, session_id: &str, name: &str, now: i64) -> FlowSnapshot {
        let mut flows = self.lock();
        let Some(flow) = flows.get_mut(session_id) else {
            return FlowSnapshot {
                status: "error",
                error_message: Some(FlowError::SessionNotFound.to_string()),
                auth_url: None,
                expires_at: None,
            };
        };
        if flow.server_name != name {
            return FlowSnapshot {
                status: "error",
                error_message: Some(FlowError::ServerMismatch.to_string()),
                auth_url: None,
                expires_at: None,
            };
        }
        if flow.expired(now) {
            flow.fail(FlowError::Expired.to_string());
        }
        let status = match flow.status {
            FlowStatus::Pending => "pending",
            FlowStatus::Authorized => "approved",
            FlowStatus::Failed => "error",
        };
        FlowSnapshot {
            status,
            error_message: flow.error.clone(),
            auth_url: Some(flow.auth_url.clone()),
            expires_at: Some(flow.expires_at),
        }
    }

    /// Abandon one flow. Pending flows fail with the stock cancelled
    /// message and their secrets are dropped; cancelling a finished flow is
    /// idempotent and never unpersists an authorized token.
    pub fn cancel(&self, session_id: &str, name: &str) -> CancelOutcome {
        self.cancel_at(session_id, name, now())
    }

    fn cancel_at(&self, session_id: &str, name: &str, now: i64) -> CancelOutcome {
        let mut flows = self.lock();
        let Some(flow) = flows.get_mut(session_id) else {
            return CancelOutcome {
                ok: false,
                status: None,
                error_message: Some(FlowError::SessionNotFound.to_string()),
            };
        };
        if flow.server_name != name {
            return CancelOutcome {
                ok: false,
                status: None,
                error_message: Some(FlowError::ServerMismatch.to_string()),
            };
        }
        match flow.status {
            FlowStatus::Authorized => CancelOutcome { ok: true, status: Some("approved"), error_message: None },
            FlowStatus::Failed => CancelOutcome { ok: true, status: Some("error"), error_message: flow.error.clone() },
            FlowStatus::Pending => {
                if flow.expired(now) {
                    flow.fail(FlowError::Expired.to_string());
                } else {
                    flow.consumed = true;
                    flow.fail("OAuth cancelled by user".to_owned());
                }
                CancelOutcome { ok: true, status: Some("error"), error_message: flow.error.clone() }
            }
        }
    }
}

impl Flows {
    /// Relay one client-captured provider redirect into its flow: validate
    /// the state binding and expiry, exchange the code at the provider's
    /// token endpoint, and on success persist the access token as the named
    /// server's single sealed store credential ([`crate::connector::set_server_api_key`],
    /// which also drops any stored Authorization header). `iss` is accepted
    /// for stock-client compatibility; the binding that matters here is the
    /// single-use state check. A wrong state is refused without consuming
    /// the flow; a well-formed callback is consumed before the exchange, so
    /// a replay is refused even when the exchange itself fails.
    pub async fn callback(
        &self,
        root: &Path,
        session_id: &str,
        name: &str,
        code: Option<&str>,
        state: Option<&str>,
        provider_error: Option<&str>,
        iss: Option<&str>,
    ) -> std::result::Result<(), FlowError> {
        let _ = iss;
        self.callback_at(root, session_id, name, code, state, provider_error, now()).await
    }

    async fn callback_at(
        &self,
        root: &Path,
        session_id: &str,
        name: &str,
        code: Option<&str>,
        state: Option<&str>,
        provider_error: Option<&str>,
        now: i64,
    ) -> std::result::Result<(), FlowError> {
        // Phase one (under the lock): bind the callback to this flow. The
        // flow is consumed before any network exchange so a replay loses.
        let exchange = {
            let mut flows = self.lock();
            let flow = flows.get_mut(session_id).ok_or(FlowError::SessionNotFound)?;
            if flow.server_name != name {
                return Err(FlowError::ServerMismatch);
            }
            if flow.expired(now) {
                flow.fail(FlowError::Expired.to_string());
                return Err(FlowError::Expired);
            }
            if flow.status == FlowStatus::Authorized {
                return Err(FlowError::AlreadyReceived);
            }
            if flow.status == FlowStatus::Failed {
                return Err(FlowError::Ended);
            }
            if flow.consumed {
                return Err(FlowError::AlreadyReceived);
            }
            let state_ok = state.is_some_and(|given| s256(given) == s256(&flow.expected_state));
            if !state_ok {
                return Err(FlowError::StateMismatch);
            }
            flow.consumed = true;
            if let Some(error) = provider_error.filter(|value| !value.is_empty()) {
                let message = provider_error_message(error);
                flow.fail(message.clone());
                return Err(FlowError::ProviderError(message));
            }
            let Some(code) = code.filter(|value| !value.is_empty()) else {
                let message = "OAuth callback did not include code or error".to_owned();
                flow.fail(message.clone());
                return Err(FlowError::ProviderError(message));
            };
            (
                flow.token_endpoint.clone(),
                flow.client_id.clone(),
                flow.client_secret.clone(),
                flow.redirect_uri.clone(),
                flow.verifier.clone(),
                flow.resource.clone(),
                code.to_owned(),
            )
        };
        let (token_endpoint, client_id, client_secret, redirect_uri, verifier, resource, code) = exchange;
        // Phase two: exchange the code. Failures land in the flow as the
        // static exchange message; provider bodies are never surfaced.
        let access_token = exchange_code(
            &token_endpoint,
            &client_id,
            client_secret.as_deref(),
            &redirect_uri,
            &verifier,
            &resource,
            &code,
        )
        .await;
        let access_token = match access_token {
            Ok(token) => token,
            Err(()) => {
                if let Some(flow) = self.lock().get_mut(session_id) {
                    flow.fail(FlowError::ExchangeFailed.to_string());
                }
                return Err(FlowError::ExchangeFailed);
            }
        };
        // Persist through the store, which seals the token and keeps it the
        // server's only credential.
        let root = root.to_owned();
        let name = name.to_owned();
        let saved = tokio::task::spawn_blocking(move || {
            crate::connector::set_server_api_key(&root, &name, &access_token)
        })
        .await
        .map_err(|_| FlowError::PersistFailed)?
        .map_err(|_| FlowError::PersistFailed);
        if let Err(error) = saved {
            if let Some(flow) = self.lock().get_mut(session_id) {
                flow.fail(FlowError::PersistFailed.to_string());
            }
            return Err(error);
        }
        if let Some(flow) = self.lock().get_mut(session_id) {
            flow.status = FlowStatus::Authorized;
            flow.error = None;
            flow.clear_secrets();
        }
        Ok(())
    }
}

fn provider_error_message(error: &str) -> String {
    let cleaned: String = error.chars().filter(|c| !c.is_control()).take(120).collect();
    format!("OAuth authorization failed: {cleaned}")
}

async fn exchange_code(
    token_endpoint: &str,
    client_id: &str,
    client_secret: Option<&str>,
    redirect_uri: &str,
    verifier: &str,
    resource: &str,
    code: &str,
) -> std::result::Result<String, ()> {
    let endpoint = https(token_endpoint).map_err(|_| ())?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("code_verifier", verifier),
        ("resource", resource),
    ];
    if let Some(secret) = client_secret.filter(|value| !value.is_empty()) {
        form.push(("client_secret", secret));
    }
    let response = client()
        .map_err(|_| ())?
        .post(endpoint.as_str())
        .form(&form)
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    let tokens: Value = response.json().await.map_err(|_| ())?;
    tokens["access_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .ok_or(())
}

/// Wait (up to 5 min) on a loopback listener for `/callback?code&state` and return the code.
pub fn wait_for_code(listener: TcpListener, state: &str) -> Result<String> {
    wait_until(listener, state, std::time::Instant::now() + Duration::from_secs(300))
}

fn wait_until(listener: TcpListener, state: &str, deadline: std::time::Instant) -> Result<String> {
    // A closed or abandoned browser tab never calls back, so the wait for a connection itself
    // has to end at the deadline.
    listener.set_nonblocking(true)?;
    loop {
        ensure!(std::time::Instant::now() < deadline, "Sign-in timed out. Start it again to retry.");
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        // Read until the request line is complete: it can arrive in several segments.
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 2048];
        while !buf.windows(2).any(|w| w == b"\r\n") && buf.len() < 16384 {
            match stream.read(&mut chunk) { Ok(0) | Err(_) => break, Ok(n) => buf.extend_from_slice(&chunk[..n]) }
        }
        let request = String::from_utf8_lossy(&buf);
        let target = request.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
        let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else { continue };
        if url.path() != "/callback" { let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"); continue; }
        let get = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
        let body = |msg: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<html><body style=\"font-family:system-ui;padding:40px\"><h2>{msg}</h2><p>You can close this tab and return to Mercury.</p></body></html>");
        if let Some(error) = get("error") { let _ = stream.write_all(body("Sign-in was not completed").as_bytes()); bail!("Sign-in failed: {error}"); }
        if get("state").as_deref() != Some(state) { let _ = stream.write_all(body("Sign-in state did not match").as_bytes()); bail!("Sign-in state mismatch"); }
        let code = get("code").context("No authorization code")?;
        let _ = stream.write_all(body("Signed in to Mercury").as_bytes());
        return Ok(code);
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Authorization {
    pub(crate) bearer: String,
    pub(crate) identity: String,
}

fn authorization_from_state(state: &Value) -> Result<Authorization> {
    ensure!(state["expires_at"].as_i64().unwrap_or(0) > now(), "MCP authorization has expired");
    let bearer = state["access_token"].as_str().filter(|value| !value.is_empty())
        .context("MCP authorization has no access token")?;
    let identity = match state["authorization_id"].as_str() {
        Some(id) => crate::prompt_snapshot::identity(&["MCP OAuth", id]),
        // Earlier sign-in records identify each authorization by its dedicated client registration.
        None => crate::prompt_snapshot::identity(&[
            "Legacy MCP OAuth",
            state["client_id"].as_str().context("MCP authorization has no client registration")?,
            state["token_endpoint"].as_str().unwrap_or_default(),
            state["resource"].as_str().unwrap_or_default(),
        ]),
    };
    Ok(Authorization { bearer: bearer.to_owned(), identity })
}

pub(crate) fn current_authorization(data: &Path, server: &str) -> Result<Option<Authorization>> {
    let path = token_path(data, server);
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let state = serde_json::from_str(&crate::secret::unseal(text.trim())?)?;
    authorization_from_state(&state).map(Some)
}

async fn lock_authorization(path: &Path) -> Result<std::fs::File> {
    let lock_path = path.with_extension("lock");
    tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path)?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    }).await?
}

/// A usable grant for this server, refreshed when close to expiry; None when unavailable.
pub(crate) async fn authorization(data: &Path, server: &str) -> Result<Option<Authorization>> {
    let path = token_path(data, server);
    if !path.exists() { return Ok(None); }
    // The token is atomically replaced. Serialize sign-in and refresh updates to the same grant.
    let _refresh = lock_authorization(&path).await?;
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(None) };
    let mut state: Value = serde_json::from_str(&crate::secret::unseal(text.trim())?)?;
    if state["expires_at"].as_i64().unwrap_or(0) > now() + 60 { return authorization_from_state(&state).map(Some); }
    let Some(refresh) = state["refresh_token"].as_str().map(str::to_owned) else { return Ok(None) };
    let endpoint = https(state["token_endpoint"].as_str().context("No token endpoint")?)?;
    let response = client()?.post(endpoint.as_str()).form(&[("grant_type", "refresh_token"), ("refresh_token", refresh.as_str()),
        ("client_id", state["client_id"].as_str().unwrap_or_default()), ("resource", state["resource"].as_str().unwrap_or_default())]).send().await?;
    if !response.status().is_success() { return Ok(None); }
    let tokens: Value = response.json().await?;
    // A reply without a token leaves the saved refresh token to be tried again next time.
    if !tokens["access_token"].is_string() { return Ok(None); }
    state["access_token"] = tokens["access_token"].clone();
    if tokens["refresh_token"].is_string() { state["refresh_token"] = tokens["refresh_token"].clone(); }
    state["expires_at"] = json!(now() + tokens["expires_in"].as_i64().unwrap_or(3600));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        return Ok(None);
    }
    let authorization = authorization_from_state(&state)?;
    save(&path, &state)?;
    Ok(Some(authorization))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mcp_oauth_requests_identify_mercury_and_refuse_redirects() {
        crate::accounts::tests::check_oauth_client(client().unwrap()).await;
    }

    use axum::{Json, Router, extract::Query, routing::{get, post}};

    async fn token(data: &Path, server: &str) -> Result<Option<String>> {
        Ok(authorization(data, server).await?.map(|grant| grant.bearer))
    }
    #[tokio::test]
    async fn discovers_registers_signs_in_and_refreshes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let issuer = base.clone();
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = issuer.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = issuer.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
            .route("/token", post(|body: String| async move {
                let refresh = body.contains("grant_type=refresh_token");
                Json(json!({"access_token": if refresh { "fresh" } else { "first" },"refresh_token":"r-1","expires_in": if refresh { 3600 } else { 0 }}))
            }))
            .route("/authorize", get(|Query(q): Query<std::collections::HashMap<String, String>>| async move { assert_eq!(q["code_challenge_method"], "S256"); "ok" }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let data = tempfile::tempdir().unwrap();
        // The "browser": follow the authorize URL's redirect_uri with a code and the same state.
        let open = |authorize: &str| {
            let url = Url::parse(authorize).unwrap();
            let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).unwrap().1.into_owned();
            let callback = format!("{}?code=abc&state={}", q("redirect_uri"), q("state"));
            std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(100)); let _ = reqwest::blocking_get(&callback); });
        };
        sign_in(data.path(), "srv", &format!("{base}/mcp"), open).await.unwrap();
        let path = token_path(data.path(), "srv");
        let original: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let grant = authorization(data.path(), "srv").await.unwrap().unwrap();
        assert_eq!(grant.bearer, "fresh", "an expired token is refreshed");
        let refreshed: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(original["authorization_id"], refreshed["authorization_id"]);
        assert!(current_authorization(data.path(), "srv").unwrap().is_some_and(|current| current == grant));
        sign_in(data.path(), "srv", &format!("{base}/mcp"), open).await.unwrap();
        let replacement = authorization(data.path(), "srv").await.unwrap().unwrap();
        assert_ne!(grant.identity, replacement.identity, "explicit sign-in starts a new grant");
        std::fs::remove_file(path).unwrap();
        assert!(current_authorization(data.path(), "srv").unwrap().is_none());
        assert_eq!(token(data.path(), "other").await.unwrap(), None);
    }

    #[test]
    fn an_abandoned_sign_in_gives_up_at_its_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let started = std::time::Instant::now();
        let waiting = std::thread::spawn(move || wait_until(listener, "s", started + Duration::from_millis(300)));
        std::thread::sleep(Duration::from_secs(3));
        assert!(waiting.is_finished(), "nobody called back, so the wait must end");
        let error = waiting.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    #[tokio::test]
    async fn a_refresh_reply_without_a_token_is_retried_next_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let app = Router::new().route("/token", post(move || {
            let call = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { if call == 0 { Json(json!({"error": "try later"})) } else { Json(json!({"access_token": "fresh", "expires_in": 3600})) } }
        }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let data = tempfile::tempdir().unwrap();
        save(&token_path(data.path(), "srv"), &json!({"access_token": "old", "refresh_token": "r-1", "expires_at": 0,
            "client_id": "c-1", "token_endpoint": format!("{base}/token"), "resource": "x"})).unwrap();
        assert_eq!(token(data.path(), "srv").await.unwrap(), None);
        assert_eq!(token(data.path(), "srv").await.unwrap().as_deref(), Some("fresh"), "the refresh token was kept and tried again");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn two_chats_share_a_rotated_refresh_token() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let endpoint = Router::new().route("/token", post({
            let calls = calls.clone();
            move || {
                let issued = calls.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    Json(if issued { json!({"access_token":"fresh","refresh_token":"rotated","expires_in":3600}) }
                         else { json!({"error":"invalid_grant"}) })
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let data = tempfile::tempdir().unwrap();
        save(&token_path(data.path(), "fixture"), &json!({"refresh_token":"old","expires_at":0,"token_endpoint":url,"client_id":"fixture"})).unwrap();
        let (first, second) = tokio::join!(token(data.path(), "fixture"), token(data.path(), "fixture"));
        assert_eq!(first.unwrap().as_deref(), Some("fresh"));
        assert_eq!(second.unwrap().as_deref(), Some("fresh"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    /// Loopback stub provider: discovery metadata, dynamic registration
    /// (issuing a client secret), and a token endpoint that records the
    /// exchange form so tests can pin what was sent without any network.
    async fn oauth_stub_provider() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let exchanges = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = exchanges.clone();
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|body: String| async move {
                assert!(body.contains("127.0.0.1:40123"), "registration carries the client redirect: {body}");
                Json(json!({"client_id":"c-1","client_secret":"reg-secret"}))
            }))
            .route("/token", post(move |body: String| {
                let recorded = recorded.clone();
                async move {
                    recorded.lock().unwrap().push(body);
                    Json(json!({"access_token":"oauth-access","refresh_token":"r-1","expires_in":3600}))
                }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        (base, exchanges)
    }

    fn oauth_state(auth_url: &str) -> String {
        Url::parse(auth_url).unwrap().query_pairs()
            .find(|(name, _)| name == "state").unwrap().1.into_owned()
    }

    fn oauth_named_server(root: &Path, url: &str) {
        crate::connector::add_server(root, "files", url, std::collections::BTreeMap::new(), None, true).unwrap();
    }

    #[tokio::test]
    async fn oauth_named_flow_persists_the_access_token_sealed_in_the_store() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, exchanges) = oauth_stub_provider().await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"))
            .await
            .unwrap();
        assert!(!started.session_id.is_empty());
        assert!(started.expires_at > now(), "start reports an expiry");
        assert!(!started.auth_url.contains("reg-secret"), "no client secret in the auth URL");
        assert!(!started.auth_url.contains("oauth-access"), "no token in the auth URL");
        // One pending flow per server at a time.
        let again = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"))
            .await
            .unwrap_err();
        assert!(matches!(again, FlowError::InProgress(_)), "{again:?}");

        let state = oauth_state(&started.auth_url);
        let pending = flows.poll(&started.session_id, "files");
        assert_eq!(pending.status, "pending");
        assert_eq!(pending.auth_url.as_deref(), Some(started.auth_url.as_str()));

        // A wrong state is refused without consuming the flow.
        let wrong = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some("wrong-state"), None, None)
            .await
            .unwrap_err();
        assert!(matches!(wrong, FlowError::StateMismatch), "{wrong:?}");
        assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());

        flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some(&base))
            .await
            .unwrap();
        let approved = flows.poll(&started.session_id, "files");
        assert_eq!(approved.status, "approved");
        let rendered = format!("{approved:?}{started:?}");
        assert!(!rendered.contains("oauth-access") && !rendered.contains("reg-secret"), "flow views never echo secrets");

        let stored = crate::connector::server(data.path(), "files").unwrap().unwrap();
        assert!(stored.has_token());
        assert_eq!(stored.auth(), "bearer");
        assert_eq!(crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap(), "oauth-access");
        let text = std::fs::read_to_string(data.path().join(crate::mcp_store::STORE_FILE)).unwrap();
        assert!(!text.contains("oauth-access") && !text.contains("reg-secret"), "store text mismatch");

        let bodies = exchanges.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        for fragment in ["grant_type=authorization_code", "code=code-1", "code_verifier=", "client_secret=reg-secret", "redirect_uri=http%3A%2F%2F127.0.0.1%3A40123%2Fcallback"] {
            assert!(bodies[0].contains(fragment), "exchange form missing {fragment}: {}", bodies[0]);
        }

        // The callback is single-use: a replay is refused.
        let replay = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap_err();
        assert!(matches!(replay, FlowError::AlreadyReceived), "{replay:?}");
    }

    #[tokio::test]
    async fn oauth_named_flows_expire_and_cancelled_flows_refuse_callbacks() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let redirect = Some("http://127.0.0.1:40123/callback");

        let started = flows.start_at(data.path(), "files", redirect, 1_000).await.unwrap();
        assert_eq!(started.expires_at, 1_000 + FLOW_TTL_SECONDS);
        let state = oauth_state(&started.auth_url);
        let expired = flows
            .callback_at(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, 1_000 + FLOW_TTL_SECONDS + 1)
            .await
            .unwrap_err();
        assert!(matches!(expired, FlowError::Expired), "{expired:?}");
        let snapshot = flows.poll_at(&started.session_id, "files", 1_000 + FLOW_TTL_SECONDS + 1);
        assert_eq!(snapshot.status, "error");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("expired")), "{snapshot:?}");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());

        let started = flows.start_at(data.path(), "files", redirect, 5_000).await.unwrap();
        let state = oauth_state(&started.auth_url);
        let cancelled = flows.cancel_at(&started.session_id, "files", 5_001);
        assert!(cancelled.ok && cancelled.status == Some("error"), "{cancelled:?}");
        let snapshot = flows.poll_at(&started.session_id, "files", 5_002);
        assert_eq!(snapshot.status, "error");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("cancelled")), "{snapshot:?}");
        let refused = flows
            .callback_at(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, 5_003)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::Ended), "{refused:?}");
        // Cancelling a finished flow is idempotent; no token was persisted.
        assert!(flows.cancel_at(&started.session_id, "files", 5_004).ok);
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
        // A flow bound to one server name does not poll under another.
        let mismatch = flows.poll_at(&started.session_id, "other", 5_004);
        assert_eq!(mismatch.status, "error");
        assert!(mismatch.error_message.as_deref().is_some_and(|m| m.contains("mismatch")), "{mismatch:?}");
    }

    #[tokio::test]
    async fn oauth_named_flow_refuses_unknown_servers_and_non_loopback_redirects() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        let flows = Flows::default();
        let ghost = flows
            .start(data.path(), "ghost", Some("http://127.0.0.1:40123/callback"))
            .await
            .unwrap_err();
        assert!(matches!(ghost, FlowError::ServerNotFound(_)), "{ghost:?}");

        oauth_named_server(data.path(), &format!("{base}/mcp"));
        for redirect in [
            None,
            Some("https://127.0.0.1:40123/callback"),
            Some("http://127.0.0.1/callback"),
            Some("http://user@127.0.0.1:40123/callback"),
            Some("http://example.com:40123/callback"),
        ] {
            let refused = flows.start(data.path(), "files", redirect).await.unwrap_err();
            assert!(matches!(refused, FlowError::InvalidRedirect(_)), "{redirect:?}: {refused:?}");
        }
        // Unknown sessions poll as the stock error status, never pending.
        let unknown = flows.poll("no-such-session", "files");
        assert_eq!(unknown.status, "error");
        assert!(unknown.error_message.as_deref().is_some_and(|m| m.contains("not found or expired")), "{unknown:?}");
    }

    mod reqwest { pub fn blocking_get(url: &str) -> std::io::Result<()> {
        use std::io::{Read, Write};
        let u = ::reqwest::Url::parse(url).unwrap();
        let mut s = std::net::TcpStream::connect((u.host_str().unwrap(), u.port().unwrap()))?;
        write!(s, "GET {}?{} HTTP/1.1\r\nHost: x\r\n\r\n", u.path(), u.query().unwrap_or(""))?;
        let mut out = String::new(); let _ = s.read_to_string(&mut out); Ok(())
    } }
}
