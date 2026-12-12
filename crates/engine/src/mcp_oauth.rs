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
//!
//! Dynamic registrations are orphaned when a flow is cancelled, expires, or
//! fails: there is no deregistration guarantee (RFC 7592 is not assumed), so
//! a client registration created for an abandoned flow may remain at the
//! provider until it is expired or revoked there. Nothing here promises to
//! clean it up.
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
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && is_loopback_url(&url)),
        "OAuth endpoints must use HTTPS"
    );
    Ok(url)
}

/// Whether `url` points at a loopback host (name or address form). The
/// single loopback definition for this module: every HTTPS-or-loopback
/// allowance goes through here so `::1`, `*.localhost`, and
/// IPv4-mapped loopback forms classify identically everywhere.
fn is_loopback_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    if host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(ip_is_loopback)
}

/// The IPv4 address embedded in an IPv4-mapped (`::ffff:a.b.c.d`),
/// IPv4-compatible (`::a.b.c.d`), or 6to4 (`2002:<v4>::/16`) IPv6
/// address, when present. Classification must look through these
/// forms: the embedded IPv4 decides reachability, not the v6 wrapper.
fn embedded_ipv4(v6: &std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let s = v6.segments();
    if s[..5] == [0; 5] && (s[5] == 0xffff || s[5] == 0) {
        return Some(std::net::Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ));
    }
    if s[0] == 0x2002 {
        return Some(std::net::Ipv4Addr::new(
            (s[1] >> 8) as u8,
            (s[1] & 0xff) as u8,
            (s[2] >> 8) as u8,
            (s[2] & 0xff) as u8,
        ));
    }
    None
}

fn ip_is_loopback(ip: std::net::IpAddr) -> bool {
    ip.is_loopback()
        || embedded_ipv4(&match ip {
            std::net::IpAddr::V6(v6) => v6,
            std::net::IpAddr::V4(_) => return false,
        })
        .is_some_and(|v4| v4.is_loopback())
}

/// Whether `ip` is anything other than a public unicast destination:
/// loopback, private, link-local, multicast, unspecified, broadcast,
/// documentation, benchmarking, CGNAT, or reserved space, looking
/// through IPv4-mapped/compatible/6to4 IPv6 forms to the embedded IPv4.
fn ip_is_non_public(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, ..] = v4.octets();
            // 100.64.0.0/10 (CGNAT) is not covered by `is_private`.
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_multicast()
                || v4.is_unspecified() || v4.is_broadcast() || v4.is_documentation()
                || a == 0 // 0.0.0.0/8 "this host on this network"
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF special (≈2 excepted addrs)
                || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
                || a >= 240 // 240.0.0.0/4 reserved (incl. broadcast)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = embedded_ipv4(&v6) {
                return ip_is_non_public(std::net::IpAddr::V4(v4));
            }
            let s = v6.segments();
            v6.is_loopback() || v6.is_multicast() || v6.is_unspecified()
                || s[0] & 0xfe00 == 0xfc00 // unique-local fc00::/7
                || s[0] & 0xffc0 == 0xfe80 // link-local fe80::/10
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation 2001:db8::/32
        }
    }
}

/// Whether `url`'s host is private, link-local, loopback, or otherwise not a
/// public destination a discovered endpoint may be steered to. Hostname
/// hosts are refused only for the never-public name suffixes here; DNS
/// resolution ([`validate_dns_targets`]) classifies the addresses a
/// hostname actually resolves to.
fn host_is_non_public(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return true };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let lowered = host.to_ascii_lowercase();
    if lowered == "localhost"
        || lowered.ends_with(".localhost")
        || lowered.ends_with(".local")
        || lowered.ends_with(".internal")
    {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(ip_is_non_public)
}

async fn resolve_host_addrs(
    host: String,
    port: u16,
) -> std::result::Result<Vec<std::net::IpAddr>, anyhow::Error> {
    let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
    Ok(addrs.into_iter().map(|addr| addr.ip()).collect())
}

/// Resolve every non-literal candidate host and refuse the set when any
/// address is non-public, so a public server's discovered endpoints
/// cannot be steered by DNS (rebinding, split-horizon) to loopback or
/// private space. Configured loopback servers keep their loopback
/// allowance and skip resolution entirely. The resolver is a parameter
/// so tests can stub resolution without a controllable DNS.
async fn validate_dns_targets<F, Fut>(
    targets: &[Url],
    configured: &Url,
    resolve: F,
) -> Result<()>
where
    F: Fn(String, u16) -> Fut,
    Fut: std::future::Future<
        Output = std::result::Result<Vec<std::net::IpAddr>, anyhow::Error>,
    >,
{
    if is_loopback_url(configured) {
        return Ok(());
    }
    let mut checked: Vec<String> = Vec::new();
    for url in targets {
        let Some(host) = url.host_str() else { continue };
        let host = host.trim_matches(|c| c == '[' || c == ']');
        if host.parse::<std::net::IpAddr>().is_ok() {
            continue; // literals are classified synchronously
        }
        let key = host.to_ascii_lowercase();
        if checked.contains(&key) {
            continue;
        }
        checked.push(key);
        let port = url
            .port()
            .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
        let addrs = resolve(host.to_owned(), port)
            .await
            .with_context(|| format!("OAuth endpoint host '{host}' could not be resolved"))?;
        ensure!(
            !addrs.is_empty() && addrs.iter().all(|ip| !ip_is_non_public(*ip)),
            "OAuth endpoint host '{host}' does not resolve to a public address"
        );
    }
    Ok(())
}

async fn validate_dns_real(targets: &[Url], configured: &Url) -> Result<()> {
    validate_dns_targets(targets, configured, |host, port| {
        resolve_host_addrs(host, port)
    })
    .await
}

/// Whether a metadata-derived endpoint may be used. Same-origin with the
/// discovered issuer is allowed over HTTPS (or loopback HTTP); a different
/// origin must be public HTTPS. Plain HTTP is allowed only when the
/// configured server URL itself is loopback and the endpoint is loopback
/// (local development stubs).
fn endpoint_allowed(endpoint: &Url, issuer: &Url, configured: &Url) -> bool {
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        return false;
    }
    if endpoint.origin() == issuer.origin() {
        return endpoint.scheme() == "https"
            || (endpoint.scheme() == "http" && is_loopback_url(endpoint));
    }
    if endpoint.scheme() == "https" && !host_is_non_public(endpoint) {
        return true;
    }
    endpoint.scheme() == "http" && is_loopback_url(configured) && is_loopback_url(endpoint)
}

/// The discovered issuer itself is held to the configured server's origin:
/// the same-origin exception must not let a public server point discovery
/// at a loopback or private issuer and then claim same-origin endpoints.
fn issuer_allowed(issuer: &Url, configured: &Url) -> bool {
    endpoint_allowed(issuer, configured, configured)
}

fn validate_discovered_endpoint(
    value: &str,
    issuer: &Url,
    configured: &Url,
    what: &str,
) -> Result<Url> {
    let url = Url::parse(value).with_context(|| format!("Invalid OAuth {what} endpoint"))?;
    ensure!(
        endpoint_allowed(&url, issuer, configured),
        "OAuth discovery returned an unacceptable {what} endpoint"
    );
    Ok(url)
}

/// Refuse discovery metadata whose endpoints steer the flow somewhere a
/// public server may not point it (loopback, private, or plain-HTTP
/// endpoints). Only string fields that are present are checked here;
/// missing endpoints fail at their point of use as before.
fn validate_metadata_endpoints(meta: &Value, issuer: &Url, configured: &Url) -> Result<()> {
    for (field, what) in [
        ("authorization_endpoint", "authorization"),
        ("token_endpoint", "token"),
        ("registration_endpoint", "registration"),
    ] {
        if let Some(value) = meta[field].as_str() {
            validate_discovered_endpoint(value, issuer, configured, what)?;
        }
    }
    Ok(())
}

fn check_deadline(deadline: std::time::Instant) -> Result<()> {
    ensure!(std::time::Instant::now() < deadline, "OAuth discovery timed out");
    Ok(())
}

fn remaining(deadline: std::time::Instant) -> Result<Duration> {
    check_deadline(deadline)?;
    Ok(deadline - std::time::Instant::now())
}

/// Issuer identity for exact `iss` binding: the full normalized issuer
/// URL (scheme, host, and path), with trailing slashes dropped. URL
/// parsing itself normalizes case and default ports, so string equality
/// after this normalization is exact issuer equality.
fn normalized_issuer(url: &Url) -> String {
    url.as_str().trim_end_matches('/').to_owned()
}

/// Largest OAuth JSON body read into memory. Discovery, registration,
/// and token responses are small documents; anything bigger is refused
/// instead of buffered unboundedly.
const MAX_OAUTH_JSON_BYTES: usize = 128 * 1024;

/// Read a response body under [`MAX_OAUTH_JSON_BYTES`] and parse it as
/// JSON. The declared content length is refused up front and the
/// streamed chunks are counted, so chunked or misdeclared oversized
/// bodies never materialize in memory either.
async fn json_capped(mut response: reqwest::Response) -> Result<Value> {
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= MAX_OAUTH_JSON_BYTES as u64),
        "OAuth response too large"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= MAX_OAUTH_JSON_BYTES,
            "OAuth response too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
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

/// Aggregate budget for all discovery candidates of one start. The
/// deadline is checked between candidates and bounds each request.
const DISCOVERY_BUDGET: Duration = Duration::from_secs(30);

/// Authorization-server metadata for an MCP server URL (RFC 9728 → RFC 8414),
/// with the validated discovered issuer. Endpoints in the metadata are
/// refused at discovery time when they fail [`endpoint_allowed`].
async fn discover_until(
    client: &Client,
    server: &Url,
    deadline: std::time::Instant,
) -> Result<(Value, Url)> {
    let origin = server.origin().ascii_serialization();
    let path = server.path().trim_end_matches('/');
    let mut issuer = Url::parse(&origin).context("Invalid OAuth issuer")?;
    for candidate in [format!("{origin}/.well-known/oauth-protected-resource{path}"), format!("{origin}/.well-known/oauth-protected-resource")] {
        check_deadline(deadline)?;
        if let Ok(r) = client.get(&candidate).timeout(remaining(deadline)?).send().await && r.status().is_success() && let Ok(meta) = json_capped(r).await
            && let Some(first) = meta["authorization_servers"].as_array().and_then(|a| a.first()).and_then(Value::as_str) {
            let discovered = Url::parse(first.trim_end_matches('/')).context("Invalid OAuth issuer")?;
            ensure!(issuer_allowed(&discovered, server), "OAuth discovery returned an unacceptable issuer");
            validate_dns_real(std::slice::from_ref(&discovered), server).await?;
            issuer = discovered;
            break;
        }
    }
    let (o, p) = (issuer.origin().ascii_serialization(), issuer.path().trim_end_matches('/').to_owned());
    let issuer_text = issuer.as_str().trim_end_matches('/');
    for candidate in [format!("{o}/.well-known/oauth-authorization-server{p}"), format!("{o}/.well-known/openid-configuration{p}"), format!("{issuer_text}/.well-known/openid-configuration")] {
        check_deadline(deadline)?;
        if let Ok(r) = client.get(&candidate).timeout(remaining(deadline)?).send().await && r.status().is_success() && let Ok(meta) = json_capped(r).await && meta["token_endpoint"].is_string() {
            validate_metadata_endpoints(&meta, &issuer, server)?;
            if let Some(given) = meta["issuer"].as_str() {
                let given = Url::parse(given).context("Invalid OAuth issuer in metadata")?;
                ensure!(
                    normalized_issuer(&given) == normalized_issuer(&issuer),
                    "OAuth metadata issuer does not match the discovered issuer"
                );
            }
            let mut targets = vec![issuer.clone()];
            for field in ["authorization_endpoint", "token_endpoint", "registration_endpoint"] {
                if let Some(value) = meta[field].as_str() {
                    targets.push(Url::parse(value).context("Invalid OAuth endpoint")?);
                }
            }
            validate_dns_real(&targets, server).await?;
            return Ok((meta, issuer));
        }
    }
    // Legacy servers: endpoints at the server's own origin.
    Ok((json!({"authorization_endpoint": format!("{origin}/authorize"), "token_endpoint": format!("{origin}/token"), "registration_endpoint": format!("{origin}/register")}), issuer))
}

/// Dynamically register a public client for `redirect`; returns the client
/// id and any client secret the provider issued (held in memory by the
/// caller, never persisted beside the plugin grant or echoed). The
/// request shares the caller's aggregate `deadline` and its response is
/// read under the body cap; the registration endpoint is re-validated
/// at this point of use against the discovered issuer.
async fn register_client(
    client: &Client,
    meta: &Value,
    issuer: &Url,
    configured: &Url,
    redirect: &str,
    deadline: std::time::Instant,
) -> Result<(String, Option<String>)> {
    let registration = meta["registration_endpoint"].as_str().context("This server does not allow app registration (no registration_endpoint)")?;
    let endpoint = validate_discovered_endpoint(registration, issuer, configured, "registration")?;
    let registered = json_capped(client.post(endpoint.as_str()).timeout(remaining(deadline)?).json(&json!({"client_name":"Mercury","redirect_uris":[redirect],
        "grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"})).send().await?
        .error_for_status().context("Client registration was refused")?).await?;
    let client_id = registered["client_id"].as_str().context("Registration returned no client_id")?.to_owned();
    let secret = registered["client_secret"].as_str().filter(|v| !v.is_empty()).map(str::to_owned);
    Ok((client_id, secret))
}

fn authorization_url(meta: &Value, issuer: &Url, configured: &Url, client_id: &str, redirect: &str, verifier: &str, state: &str, resource: &str) -> Result<Url> {
    let mut authorize = validate_discovered_endpoint(
        meta["authorization_endpoint"].as_str().context("No authorization endpoint")?,
        issuer,
        configured,
        "authorization",
    )?;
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
    if parsed.scheme() != "http" || !is_loopback_url(&parsed)
        || parsed.port().is_none() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid());
    }
    let path = if parsed.path().is_empty() { "/callback" } else { parsed.path() };
    // `host_str` for an IPv6 host includes the brackets; strip them so
    // the re-bracketing below does not double them.
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let host = if host.contains(':') { format!("[{host}]") } else { host.to_owned() };
    Ok(format!("http://{host}:{}{path}", parsed.port().unwrap()))
}

/// Browser sign-in for one server. Blocks until the callback arrives (5 min) or fails.
pub async fn sign_in(data: &Path, server: &str, url: &str, open: impl Fn(&str)) -> Result<()> {
    let client = client()?;
    let server_url = https(url)?;
    // One aggregate deadline bounds discovery, registration, and the
    // token exchange of this sign-in.
    let deadline = std::time::Instant::now() + DISCOVERY_BUDGET;
    let (meta, issuer) = discover_until(&client, &server_url, deadline).await?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr()?.port());
    let (client_id, client_secret) = register_client(&client, &meta, &issuer, &server_url, &redirect, deadline).await?;
    let (verifier, state) = (random(32), random(16));
    let authorize = authorization_url(&meta, &issuer, &server_url, &client_id, &redirect, &verifier, &state, server_url.as_str())?;
    open(authorize.as_str());
    let expected = state.clone();
    let code = tokio::task::spawn_blocking(move || wait_for_code(listener, &expected)).await??;
    // Re-validate at the point of use against the discovered issuer.
    let token_endpoint = validate_discovered_endpoint(
        meta["token_endpoint"].as_str().context("No token endpoint")?,
        &issuer,
        &server_url,
        "token",
    )?;
    validate_dns_real(std::slice::from_ref(&token_endpoint), &server_url).await?;
    // A secret the provider issued at registration is presented with
    // client_secret_post; with no registered secret none is sent.
    let mut form: Vec<(&str, &str)> = vec![("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", redirect.as_str()),
        ("client_id", client_id.as_str()), ("code_verifier", verifier.as_str()), ("resource", server_url.as_str())];
    if let Some(secret) = client_secret.as_deref().filter(|value| !value.is_empty()) {
        form.push(("client_secret", secret));
        form.push(("token_endpoint_auth_method", "client_secret_post"));
    }
    let exchange_deadline = std::time::Instant::now() + DISCOVERY_BUDGET;
    let tokens: Value = json_capped(client.post(token_endpoint.as_str()).timeout(remaining(exchange_deadline)?).form(&form).send().await?.error_for_status().context("Token exchange failed")?).await?;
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
/// Most recent terminal flows retained regardless of pending-flow expiry, so
/// an approved poll result stays stable until count-evicted.
const MAX_TERMINAL_FLOWS: usize = 16;
/// Wrong-state / wrong-issuer callbacks tolerated per flow before it fails.
const MAX_CALLBACK_ATTEMPTS: u32 = 5;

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
    IssMismatch,
    CredentialClobber,
    ServerChanged,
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
            FlowError::IssMismatch => write!(f, "OAuth callback issuer mismatch"),
            FlowError::CredentialClobber => write!(f, "MCP server already has a credential or is disabled; pass replace=true to re-authorize"),
            FlowError::ServerChanged => write!(f, "MCP server changed during OAuth flow; refusing to save token"),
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
    /// Reserved atomically at start, before discovery fills the fields.
    Starting,
    Pending,
    /// A callback was consumed and the code exchange is in flight. Poll
    /// still reports `pending`; cancel/expiry here wins over persist.
    Exchanging,
    Authorized,
    Failed,
}

impl FlowStatus {
    fn is_terminal(self) -> bool {
        matches!(self, FlowStatus::Authorized | FlowStatus::Failed)
    }
    fn is_active(self) -> bool {
        matches!(self, FlowStatus::Starting | FlowStatus::Pending | FlowStatus::Exchanging)
    }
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
    /// Full normalized discovered issuer (path included) for exact
    /// `iss` binding at callback time.
    issuer: String,
    /// Stored credential shape captured at start; the persist CAS
    /// requires the live store entry to still match it exactly.
    credential_snapshot: crate::mcp_store::CredentialSnapshot,
    /// Whether the caller explicitly authorized replacing an existing
    /// credential when this flow was reserved.
    replace: bool,
    expires_at: i64,
    status: FlowStatus,
    error: Option<String>,
    consumed: bool,
    attempts: u32,
    seq: u64,
}

impl PendingFlow {
    fn clear_secrets(&mut self) {
        // The engine has no zeroize dependency, so secret material is
        // dropped here rather than scrubbed; `clear` also releases the
        // authorization URL (which carries PKCE/state material in its
        // query) on every terminal transition.
        self.verifier.clear();
        self.client_secret = None;
        self.expected_state.clear();
        self.auth_url.clear();
        self.credential_snapshot.token = None;
        self.credential_snapshot.authorization_header = None;
    }

    fn fail(&mut self, message: String) {
        self.status = FlowStatus::Failed;
        self.error = Some(message);
        self.clear_secrets();
    }

    fn expired(&self, now: i64) -> bool {
        self.status.is_active() && now >= self.expires_at
    }
}

/// Count one refused callback (wrong state or issuer) against the flow,
/// failing it once the attempt budget is spent.
fn attempt_failure(flow: &mut PendingFlow, error: FlowError) -> FlowError {
    flow.attempts = flow.attempts.saturating_add(1);
    if flow.attempts >= MAX_CALLBACK_ATTEMPTS {
        flow.fail(error.to_string());
    }
    error
}

/// Whether a callback `iss` binds exactly to the discovered issuer:
/// full normalized URL equality (path included, trailing slash and
/// default port normalized away by parsing), never origin-only.
fn iss_matches(iss: &str, issuer: &str) -> bool {
    Url::parse(iss).is_ok_and(|url| {
        url.username().is_empty()
            && url.password().is_none()
            && normalized_issuer(&url) == issuer.trim_end_matches('/')
    })
}

/// Bounded in-memory registry of named-server OAuth flows. See the module
/// docs: flows expire, are single-use, and do not survive a restart.
#[derive(Default)]
pub struct Flows {
    flows: std::sync::Mutex<std::collections::HashMap<String, PendingFlow>>,
    next_seq: std::sync::atomic::AtomicU64,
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

    /// Drop expired active flows. Terminal flows are retained by count
    /// (the most recent [`MAX_TERMINAL_FLOWS`]) regardless of the expiry
    /// that applied while they were pending, so an approved poll result
    /// stays stable until count-evicted instead of flipping to
    /// session-not-found at the flow's expires_at. Called on start, like
    /// the stock registry.
    fn purge(&self, now: i64) {
        self.purge_except(now, None);
    }

    /// [`Flows::purge`] keeping one flow (the poll/cancel/callback
    /// target) so entry-point purges never remove the flow being
    /// operated on before its own expiry handling runs.
    fn purge_except(&self, now: i64, keep: Option<&str>) {
        let mut flows = self.lock();
        flows.retain(|id, flow| {
            Some(id.as_str()) == keep || flow.status.is_terminal() || flow.expires_at > now
        });
        self.evict_terminal(&mut flows);
        while flows.len() >= MAX_RETAINED_FLOWS {
            if self.evict_oldest_terminal(&mut flows).is_none() {
                break;
            }
        }
    }

    /// Evict oldest terminal flows (by insertion sequence) until at most
    /// [`MAX_TERMINAL_FLOWS`] remain.
    fn evict_terminal(
        &self,
        flows: &mut std::collections::HashMap<String, PendingFlow>,
    ) {
        while flows.values().filter(|flow| flow.status.is_terminal()).count() > MAX_TERMINAL_FLOWS
            && self.evict_oldest_terminal(flows).is_some()
        {}
    }

    fn evict_oldest_terminal(
        &self,
        flows: &mut std::collections::HashMap<String, PendingFlow>,
    ) -> Option<String> {
        let oldest = flows
            .iter()
            .filter(|(_, flow)| flow.status.is_terminal())
            .min_by_key(|(_, flow)| flow.seq)
            .map(|(id, _)| id.clone())?;
        flows.remove(&oldest);
        Some(oldest)
    }

    /// Atomically reserve a placeholder flow: expired active flows are
    /// dropped, the one-per-server rule and the pending cap are checked,
    /// and the `Starting` placeholder is inserted, all under one lock
    /// acquisition. A concurrent start for the same server therefore
    /// sees the reservation instead of racing discovery.
    fn reserve(
        &self,
        server_name: &str,
        resource: String,
        credential_snapshot: crate::mcp_store::CredentialSnapshot,
        replace: bool,
        now: i64,
    ) -> std::result::Result<String, FlowError> {
        let mut flows = self.lock();
        flows.retain(|_, flow| flow.status.is_terminal() || flow.expires_at > now);
        let mut active = 0;
        for flow in flows.values() {
            if flow.status.is_active() {
                active += 1;
                if flow.server_name == server_name {
                    return Err(FlowError::InProgress(format!(
                        "MCP OAuth for '{server_name}' is already in progress"
                    )));
                }
            }
        }
        if active >= MAX_PENDING_FLOWS {
            return Err(FlowError::TooMany);
        }
        let session_id = random(24);
        let seq = self.next_seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        flows.insert(
            session_id.clone(),
            PendingFlow {
                server_name: server_name.to_owned(),
                resource,
                client_id: String::new(),
                client_secret: None,
                token_endpoint: String::new(),
                redirect_uri: String::new(),
                verifier: String::new(),
                expected_state: String::new(),
                auth_url: String::new(),
                issuer: String::new(),
                credential_snapshot,
                replace,
                expires_at: now + FLOW_TTL_SECONDS,
                status: FlowStatus::Starting,
                error: None,
                consumed: false,
                attempts: 0,
                seq,
            },
        );
        Ok(session_id)
    }

    /// Remove a `Starting` placeholder whose discovery or registration
    /// failed, so a retry is not blocked by a flow that never started.
    fn rollback_placeholder(&self, session_id: &str) {
        let mut flows = self.lock();
        if flows.get(session_id).is_some_and(|flow| flow.status == FlowStatus::Starting) {
            flows.remove(session_id);
        }
    }

    /// Fail a flow only while it is still exchanging; a cancel or expiry
    /// that landed mid-exchange keeps its own terminal reason.
    fn fail_if_exchanging(&self, session_id: &str, message: String) -> bool {
        let mut flows = self.lock();
        match flows.get_mut(session_id) {
            Some(flow) if flow.status == FlowStatus::Exchanging => {
                flow.fail(message);
                true
            }
            _ => false,
        }
    }
}

/// Removes a still-`Starting` placeholder when the owning start future
/// is dropped mid-discovery or mid-registration, so an abandoned start
/// cannot leak the server's one-flow slot or a pending-capacity slot
/// until expiry. Disarmed once the flow reaches `Pending` (the rollback
/// it performs is a no-op for any non-`Starting` flow regardless).
struct StartingGuard<'a> {
    flows: &'a Flows,
    session_id: String,
    armed: bool,
}

impl StartingGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.flows.rollback_placeholder(&self.session_id);
        }
    }
}

impl Flows {
    /// Begin a flow for the named server `name` in the profile store under
    /// `root`. `client_redirect_uri` is required: the gateway binds no
    /// callback listener, so the client hosts its own loopback redirect and
    /// relays the result through [`Flows::callback`]. A server that already
    /// has a credential (stored or environment-sourced) or is disabled is
    /// refused unless `replace` is true, so re-authorization never silently
    /// clobbers the credential in use.
    pub async fn start(
        &self,
        root: &Path,
        name: &str,
        client_redirect_uri: Option<&str>,
        replace: bool,
    ) -> std::result::Result<StartedFlow, FlowError> {
        self.start_at(root, name, client_redirect_uri, replace, now()).await
    }

    async fn start_at(
        &self,
        root: &Path,
        name: &str,
        client_redirect_uri: Option<&str>,
        replace: bool,
        now: i64,
    ) -> std::result::Result<StartedFlow, FlowError> {
        let began = std::time::Instant::now();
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
        // `auth() == "bearer"` also covers a credential held only as a
        // stored Authorization header (Basic, or a `Bearer ${VAR}`
        // template), which `has_token`/`env_token` alone would miss and
        // the persist would silently strip.
        if !replace && (!server.enabled || server.has_token() || server.env_token || server.auth() == "bearer") {
            return Err(FlowError::CredentialClobber);
        }
        let server_url = https(&server.url).map_err(|error| FlowError::Discovery(error.to_string()))?;
        // Snapshot the stored credential shape before reserving, from
        // the same raw view the persist CAS will compare against.
        let credential_snapshot = crate::connector::credential_snapshot(root, name)
            .map_err(|error| FlowError::Discovery(error.to_string()))?
            .ok_or_else(|| FlowError::ServerNotFound(name.to_owned()))?;
        self.purge(now);
        // Atomic reserve: the placeholder is visible to concurrent starts
        // (and counts against the caps) from this lock acquisition on.
        let session_id = self.reserve(name, server_url.to_string(), credential_snapshot, replace, now)?;
        // If this future is dropped mid-discovery, the guard removes
        // the still-`Starting` placeholder instead of leaking it.
        let mut guard = StartingGuard { flows: self, session_id: session_id.clone(), armed: true };
        let prepared = async {
            let http = client().map_err(|error| FlowError::Discovery(error.to_string()))?;
            // Discovery and registration share one aggregate deadline.
            let deadline = began + DISCOVERY_BUDGET;
            let (meta, issuer) = discover_until(&http, &server_url, deadline)
                .await
                .map_err(|error| FlowError::Discovery(error.to_string()))?;
            // Re-validate the token endpoint at this point of use
            // against the discovered issuer (not merely "usable URL").
            let token_endpoint = validate_discovered_endpoint(
                meta["token_endpoint"].as_str().context("No token endpoint").map_err(|error: anyhow::Error| FlowError::Discovery(error.to_string()))?,
                &issuer,
                &server_url,
                "token",
            )
            .map_err(|error| FlowError::Discovery(error.to_string()))?;
            validate_dns_real(std::slice::from_ref(&token_endpoint), &server_url)
                .await
                .map_err(|error| FlowError::Discovery(error.to_string()))?;
            let (client_id, client_secret) = register_client(&http, &meta, &issuer, &server_url, &redirect, deadline)
                .await
                .map_err(|error| FlowError::Discovery(error.to_string()))?;
            let (verifier, state) = (random(32), random(32));
            let auth_url = authorization_url(&meta, &issuer, &server_url, &client_id, &redirect, &verifier, &state, server_url.as_str())
                .map(|url| url.to_string())
                .map_err(|error| FlowError::Discovery(error.to_string()))?;
            Ok::<_, FlowError>((
                client_id,
                client_secret,
                token_endpoint.to_string(),
                redirect,
                verifier,
                state,
                auth_url,
                normalized_issuer(&issuer),
            ))
        }
        .await;
        let (client_id, client_secret, token_endpoint, redirect, verifier, state, auth_url, issuer) =
            match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.rollback_placeholder(&session_id);
                    return Err(error);
                }
            };
        // Expiry is measured from discovery-complete time, not from the
        // moment the caller entered start.
        let expires_at = now + began.elapsed().as_secs() as i64 + FLOW_TTL_SECONDS;
        let mut flows = self.lock();
        let Some(flow) = flows.get_mut(&session_id) else {
            return Err(FlowError::Ended);
        };
        if flow.status != FlowStatus::Starting {
            // Cancelled (or expired) while discovery was in flight; the
            // session was never handed out, so drop the reservation.
            flows.remove(&session_id);
            return Err(FlowError::Ended);
        }
        flow.client_id = client_id;
        flow.client_secret = client_secret;
        flow.token_endpoint = token_endpoint;
        flow.redirect_uri = redirect;
        flow.verifier = verifier;
        flow.expected_state = state;
        flow.auth_url = auth_url.clone();
        flow.issuer = issuer;
        flow.expires_at = expires_at;
        flow.status = FlowStatus::Pending;
        guard.disarm();
        Ok(StartedFlow { session_id, auth_url, expires_at })
    }

    /// Snapshot one flow. Unknown, mismatched, and expired sessions report
    /// the stock `error` status with a distinguishing message.
    pub fn poll(&self, session_id: &str, name: &str) -> FlowSnapshot {
        self.poll_at(session_id, name, now())
    }

    fn poll_at(&self, session_id: &str, name: &str, now: i64) -> FlowSnapshot {
        self.purge_except(now, Some(session_id));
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
        // Starting, pending, and exchanging all report the wire `pending`;
        // terminal flows omit the authorization URL.
        let status = match flow.status {
            FlowStatus::Starting | FlowStatus::Pending | FlowStatus::Exchanging => "pending",
            FlowStatus::Authorized => "approved",
            FlowStatus::Failed => "error",
        };
        let auth_url = if flow.status.is_terminal() || flow.auth_url.is_empty() {
            None
        } else {
            Some(flow.auth_url.clone())
        };
        FlowSnapshot {
            status,
            error_message: flow.error.clone(),
            auth_url,
            expires_at: Some(flow.expires_at),
        }
    }

    /// Abandon one flow. Active flows (including one mid-exchange) fail
    /// with the stock cancelled message and their secrets are dropped; a
    /// cancel landing during the exchange wins, so the in-flight callback
    /// aborts before persisting. Cancelling a finished flow is idempotent
    /// and never unpersists an authorized token.
    pub fn cancel(&self, session_id: &str, name: &str) -> CancelOutcome {
        self.cancel_at(session_id, name, now())
    }

    fn cancel_at(&self, session_id: &str, name: &str, now: i64) -> CancelOutcome {
        self.purge_except(now, Some(session_id));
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
            FlowStatus::Starting | FlowStatus::Pending | FlowStatus::Exchanging => {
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
    /// the state and issuer bindings and expiry, exchange the code at the
    /// provider's token endpoint, and on success persist the access token
    /// as the named server's single sealed store credential
    /// ([`crate::connector::set_server_api_key_if_snapshot_matches`],
    /// which also drops any stored Authorization header and only writes
    /// when the stored entry still matches the flow's credential
    /// snapshot exactly). A wrong state or
    /// issuer is refused without consuming the flow, but counts toward a
    /// small attempt budget that fails the flow. A well-formed callback
    /// moves the flow to `Exchanging` before the network exchange, so a
    /// replay is refused even when the exchange itself fails; a cancel or
    /// expiry landing during the exchange wins — the status and expiry
    /// re-check, the persist, and the Authorized transition are atomic
    /// under one lock acquisition, so the token is never saved for a
    /// flow that is no longer exchanging.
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
        self.callback_at(root, session_id, name, code, state, provider_error, iss, now()).await
    }

    async fn callback_at(
        &self,
        root: &Path,
        session_id: &str,
        name: &str,
        code: Option<&str>,
        state: Option<&str>,
        provider_error: Option<&str>,
        iss: Option<&str>,
        now: i64,
    ) -> std::result::Result<(), FlowError> {
        let began = std::time::Instant::now();
        self.purge_except(now, Some(session_id));
        // Phase one (under the lock): bind the callback to this flow. The
        // flow is consumed and moved to Exchanging before any network
        // exchange so a replay loses and a mid-exchange cancel is visible.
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
            match flow.status {
                FlowStatus::Authorized | FlowStatus::Exchanging => {
                    return Err(FlowError::AlreadyReceived);
                }
                FlowStatus::Failed | FlowStatus::Starting => {
                    return Err(FlowError::Ended);
                }
                FlowStatus::Pending => {}
            }
            if flow.consumed {
                return Err(FlowError::AlreadyReceived);
            }
            if let Some(given) = iss.filter(|value| !value.is_empty())
                && !iss_matches(given, &flow.issuer)
            {
                return Err(attempt_failure(flow, FlowError::IssMismatch));
            }
            let state_ok = state.is_some_and(|given| s256(given) == s256(&flow.expected_state));
            if let Some(error) = provider_error.filter(|value| !value.is_empty()) {
                // A provider error with a matching session (and matching
                // state when one was supplied) consumes and fails the
                // flow; a wrong supplied state counts as a bad attempt.
                if state.is_some() && !state_ok {
                    return Err(attempt_failure(flow, FlowError::StateMismatch));
                }
                flow.consumed = true;
                let message = provider_error_message(error);
                flow.fail(message.clone());
                return Err(FlowError::ProviderError(message));
            }
            if !state_ok {
                return Err(attempt_failure(flow, FlowError::StateMismatch));
            }
            flow.consumed = true;
            let Some(code) = code.filter(|value| !value.is_empty()) else {
                let message = "OAuth callback did not include code or error".to_owned();
                flow.fail(message.clone());
                return Err(FlowError::ProviderError(message));
            };
            // Re-validate the stored token endpoint at this point of
            // use against the discovered issuer and the configured
            // server URL before any network exchange.
            let issuer_url = Url::parse(&flow.issuer).ok();
            let configured_url = Url::parse(&flow.resource).ok();
            let validated_endpoint = match (issuer_url, configured_url) {
                (Some(issuer_url), Some(configured_url)) => {
                    validate_discovered_endpoint(&flow.token_endpoint, &issuer_url, &configured_url, "token").ok()
                }
                _ => None,
            };
            let Some(validated_endpoint) = validated_endpoint else {
                flow.fail(FlowError::ExchangeFailed.to_string());
                return Err(FlowError::ExchangeFailed);
            };
            flow.status = FlowStatus::Exchanging;
            (
                validated_endpoint,
                flow.client_id.clone(),
                flow.client_secret.clone(),
                flow.redirect_uri.clone(),
                flow.verifier.clone(),
                flow.resource.clone(),
                flow.credential_snapshot.clone(),
                flow.replace,
                code.to_owned(),
            )
        };
        let (token_endpoint, client_id, client_secret, redirect_uri, verifier, resource, credential_snapshot, _flow_replace, code) = exchange;
        // Phase two: exchange the code. Failures land in the flow as the
        // static exchange message while it is still exchanging; provider
        // bodies are never surfaced.
        // Point-of-use DNS re-check of the validated endpoint host for
        // public configured servers (a no-op allowance for loopback).
        let dns_ok = match Url::parse(&resource) {
            Ok(configured_url) => {
                validate_dns_real(std::slice::from_ref(&token_endpoint), &configured_url).await.is_ok()
            }
            Err(_) => false,
        };
        if !dns_ok {
            if self.fail_if_exchanging(session_id, FlowError::ExchangeFailed.to_string()) {
                return Err(FlowError::ExchangeFailed);
            }
            return Err(FlowError::Ended);
        }
        let access_token = exchange_code(
            &token_endpoint,
            &client_id,
            client_secret.as_deref(),
            &redirect_uri,
            &verifier,
            &resource,
            &code,
            began + DISCOVERY_BUDGET,
        )
        .await;
        let access_token = match access_token {
            Ok(token) => token,
            Err(()) => {
                if self.fail_if_exchanging(session_id, FlowError::ExchangeFailed.to_string()) {
                    return Err(FlowError::ExchangeFailed);
                }
                return Err(FlowError::Ended);
            }
        };
        // Pre-validate token normalization at finalize time so a token the
        // store would refuse fails the flow instead of authorizing it.
        let access_token = match crate::mcp_store::normalize_credential(&access_token) {
            Ok(token) => token,
            Err(_) => {
                if self.fail_if_exchanging(session_id, FlowError::PersistFailed.to_string()) {
                    return Err(FlowError::PersistFailed);
                }
                return Err(FlowError::Ended);
            }
        };
        // Atomic finalize: the status check, a fresh expiry check, the
        // synchronous snapshot CAS persist, and the Authorized
        // transition all happen under one Flows lock acquisition, so a
        // cancel or expiry cannot land between check and persist. A
        // cancel attempted during the persist blocks on this lock and
        // then observes the authorized flow; an exchange that crossed
        // the flow expiry fails here with the token unpersisted. The
        // snapshot CAS is exact whether or not `replace` authorized
        // overwriting the credential present at start: anything
        // installed after the snapshot is a different credential shape.
        let persist_now = now + began.elapsed().as_secs() as i64;
        let mut flows = self.lock();
        let Some(flow) = flows.get_mut(session_id) else {
            return Err(FlowError::Ended);
        };
        if flow.status != FlowStatus::Exchanging {
            return Err(FlowError::Ended);
        }
        if flow.expired(persist_now) {
            flow.fail(FlowError::Expired.to_string());
            return Err(FlowError::Expired);
        }
        debug_assert_eq!(flow.credential_snapshot, credential_snapshot);
        match crate::connector::set_server_api_key_if_snapshot_matches(root, name, &access_token, &credential_snapshot) {
            Ok(Some(_)) => {
                flow.status = FlowStatus::Authorized;
                flow.error = None;
                flow.clear_secrets();
                Ok(())
            }
            Ok(None) => {
                flow.fail(FlowError::ServerChanged.to_string());
                Err(FlowError::ServerChanged)
            }
            Err(_) => {
                flow.fail(FlowError::PersistFailed.to_string());
                Err(FlowError::PersistFailed)
            }
        }
    }
}

fn provider_error_message(error: &str) -> String {
    let cleaned: String = error.chars().filter(|c| !c.is_control()).take(120).collect();
    format!("OAuth authorization failed: {cleaned}")
}

async fn exchange_code(
    endpoint: &Url,
    client_id: &str,
    client_secret: Option<&str>,
    redirect_uri: &str,
    verifier: &str,
    resource: &str,
    code: &str,
    deadline: std::time::Instant,
) -> std::result::Result<String, ()> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("code_verifier", verifier),
        ("resource", resource),
    ];
    // A registered secret is presented via client_secret_post; with no
    // registered secret the exchange sends no secret at all.
    if let Some(secret) = client_secret.filter(|value| !value.is_empty()) {
        form.push(("client_secret", secret));
        form.push(("token_endpoint_auth_method", "client_secret_post"));
    }
    let response = client()
        .map_err(|_| ())?
        .post(endpoint.as_str())
        .timeout(remaining(deadline).map_err(|_| ())?)
        .form(&form)
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    let tokens: Value = json_capped(response).await.map_err(|_| ())?;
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
    let tokens: Value = json_capped(response).await?;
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
        oauth_stub_provider_with_secret(true).await
    }

    async fn oauth_stub_provider_with_secret(
        with_secret: bool,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let exchanges = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = exchanges.clone();
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(move |body: String| async move {
                assert!(body.contains("127.0.0.1:40123"), "registration carries the client redirect: {body}");
                if with_secret {
                    Json(json!({"client_id":"c-1","client_secret":"reg-secret"}))
                } else {
                    Json(json!({"client_id":"c-1"}))
                }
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
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        assert!(!started.session_id.is_empty());
        assert!(started.expires_at > now(), "start reports an expiry");
        assert!(!started.auth_url.contains("reg-secret"), "no client secret in the auth URL");
        assert!(!started.auth_url.contains("oauth-access"), "no token in the auth URL");
        // One pending flow per server at a time.
        let again = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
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
        assert_eq!(approved.auth_url, None, "terminal flows omit the auth URL");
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
        for fragment in ["grant_type=authorization_code", "code=code-1", "code_verifier=", "client_secret=reg-secret", "token_endpoint_auth_method=client_secret_post", "redirect_uri=http%3A%2F%2F127.0.0.1%3A40123%2Fcallback"] {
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

        let started = flows.start_at(data.path(), "files", redirect, false, 1_000).await.unwrap();
        assert_eq!(started.expires_at, 1_000 + FLOW_TTL_SECONDS);
        let state = oauth_state(&started.auth_url);
        let expired = flows
            .callback_at(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None, 1_000 + FLOW_TTL_SECONDS + 1)
            .await
            .unwrap_err();
        assert!(matches!(expired, FlowError::Expired), "{expired:?}");
        let snapshot = flows.poll_at(&started.session_id, "files", 1_000 + FLOW_TTL_SECONDS + 1);
        assert_eq!(snapshot.status, "error");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("expired")), "{snapshot:?}");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());

        let started = flows.start_at(data.path(), "files", redirect, false, 5_000).await.unwrap();
        let state = oauth_state(&started.auth_url);
        let cancelled = flows.cancel_at(&started.session_id, "files", 5_001);
        assert!(cancelled.ok && cancelled.status == Some("error"), "{cancelled:?}");
        let snapshot = flows.poll_at(&started.session_id, "files", 5_002);
        assert_eq!(snapshot.status, "error");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("cancelled")), "{snapshot:?}");
        let refused = flows
            .callback_at(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None, 5_003)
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
            .start(data.path(), "ghost", Some("http://127.0.0.1:40123/callback"), false)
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
            let refused = flows.start(data.path(), "files", redirect, false).await.unwrap_err();
            assert!(matches!(refused, FlowError::InvalidRedirect(_)), "{redirect:?}: {refused:?}");
        }
        // Unknown sessions poll as the stock error status, never pending.
        let unknown = flows.poll("no-such-session", "files");
        assert_eq!(unknown.status, "error");
        assert!(unknown.error_message.as_deref().is_some_and(|m| m.contains("not found or expired")), "{unknown:?}");
    }

    #[tokio::test]
    async fn oauth_cancel_during_exchange_does_not_persist_or_authorize() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        // Token endpoint gated on a Notify so the cancel lands mid-exchange.
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1","client_secret":"reg-secret"})) }))
            .route("/token", post({
                let entered = entered.clone();
                let release = release.clone();
                move |_body: String| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Json(json!({"access_token":"oauth-access","expires_in":3600}))
                    }
                }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = std::sync::Arc::new(Flows::default());
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        let state = oauth_state(&started.auth_url);
        let root = data.path().to_owned();
        let session_id = started.session_id.clone();
        let exchanging = {
            let flows = flows.clone();
            tokio::spawn(async move {
                flows
                    .callback(&root, &session_id, "files", Some("code-1"), Some(&state), None, None)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("token endpoint entered");
        // Poll during exchanging still reports pending (wire-compatible).
        assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
        let cancelled = flows.cancel(&started.session_id, "files");
        assert!(cancelled.ok && cancelled.status == Some("error"), "{cancelled:?}");
        release.notify_one();
        let result = exchanging.await.unwrap();
        assert!(matches!(result, Err(FlowError::Ended)), "{result:?}");
        assert!(
            !crate::connector::server(data.path(), "files").unwrap().unwrap().has_token(),
            "a token exchanged after cancel must not persist"
        );
        let snapshot = flows.poll(&started.session_id, "files");
        assert_eq!(snapshot.status, "error", "{snapshot:?}");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("cancelled")), "{snapshot:?}");
        assert_eq!(snapshot.auth_url, None);
    }

    #[tokio::test]
    async fn oauth_server_url_change_mid_flow_refuses_persist() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        let state = oauth_state(&started.auth_url);
        // Substitute the server URL under the same name before the callback.
        assert!(crate::connector::remove_server(data.path(), "files").unwrap());
        crate::connector::add_server(
            data.path(),
            "files",
            "http://127.0.0.1:9/mcp",
            std::collections::BTreeMap::new(),
            None,
            true,
        )
        .unwrap();
        let refused = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::ServerChanged), "{refused:?}");
        let stored = crate::connector::server(data.path(), "files").unwrap().unwrap();
        assert_eq!(stored.url, "http://127.0.0.1:9/mcp");
        assert!(!stored.has_token(), "no token may land on the substituted entry");
        let snapshot = flows.poll(&started.session_id, "files");
        assert_eq!(snapshot.status, "error", "{snapshot:?}");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("changed")), "{snapshot:?}");
    }

    #[test]
    fn oauth_discovery_metadata_steering_is_refused_for_public_servers() {
        let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
        let issuer = Url::parse("https://auth.example.com").unwrap();
        for bad in [
            "http://127.0.0.1:9999/token",
            "https://127.0.0.1/token",
            "http://localhost:9999/token",
            "https://10.0.0.5/token",
            "https://192.168.1.5/token",
            "https://169.254.169.254/latest/token",
            "https://[fd00::1]/token",
            "https://[fe80::1]/token",
            "https://[::ffff:127.0.0.1]/token",
            "https://[::ffff:10.0.0.1]/token",
            "https://[::ffff:169.254.169.254]/token",
            "https://[2001:db8::1]/token",
            "http://auth.example.com/token",
            "https://user@auth.example.com/token",
        ] {
            let meta = json!({
                "authorization_endpoint": "https://auth.example.com/authorize",
                "token_endpoint": bad,
                "registration_endpoint": "https://auth.example.com/register",
            });
            assert!(
                validate_metadata_endpoints(&meta, &issuer, &configured).is_err(),
                "token endpoint {bad} must be refused for a public configured server"
            );
        }
        // A loopback steering attempt on the registration endpoint too.
        let meta = json!({
            "token_endpoint": "https://auth.example.com/token",
            "registration_endpoint": "http://127.0.0.1:9999/register",
        });
        assert!(validate_metadata_endpoints(&meta, &issuer, &configured).is_err());
        // Same-origin issuer endpoints and public HTTPS elsewhere are fine.
        for good in ["https://auth.example.com/token", "https://other.example.net/token"] {
            let meta = json!({"token_endpoint": good});
            assert!(
                validate_metadata_endpoints(&meta, &issuer, &configured).is_ok(),
                "token endpoint {good} must be accepted"
            );
        }
        // The issuer itself may not be steered to loopback or plaintext.
        assert!(!issuer_allowed(&Url::parse("http://127.0.0.1:9999").unwrap(), &configured));
        assert!(!issuer_allowed(&Url::parse("https://127.0.0.1").unwrap(), &configured));
        assert!(issuer_allowed(&Url::parse("https://auth.example.com").unwrap(), &configured));
        // A loopback-configured server keeps working with loopback stubs.
        let local = Url::parse("http://127.0.0.1:1234/mcp").unwrap();
        let local_issuer = Url::parse("http://127.0.0.1:1234").unwrap();
        for good in ["http://127.0.0.1:1234/token", "http://127.0.0.1:9999/token"] {
            let meta = json!({"token_endpoint": good});
            assert!(
                validate_metadata_endpoints(&meta, &local_issuer, &local).is_ok(),
                "loopback stub endpoint {good} must be accepted for a loopback server"
            );
        }
        let meta = json!({"token_endpoint": "http://example.com/token"});
        assert!(validate_metadata_endpoints(&meta, &local_issuer, &local).is_err());
    }

    #[tokio::test]
    async fn oauth_discovery_deadline_is_enforced_between_candidates() {
        let http = client().unwrap();
        let server = Url::parse("https://mcp.example.com/mcp").unwrap();
        let deadline = std::time::Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);
        let error = discover_until(&http, &server, deadline).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    #[tokio::test]
    async fn oauth_concurrent_starts_reserve_exactly_one_flow() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        // Discovery gated so the first start is still in flight (its
        // Starting placeholder reserved) when the second start arrives.
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({
                let i = base.clone();
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let i = i.clone();
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Json(json!({"authorization_servers":[i]}))
                    }
                }
            }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = std::sync::Arc::new(Flows::default());
        let first = {
            let flows = flows.clone();
            let root = data.path().to_owned();
            tokio::spawn(async move {
                flows.start(&root, "files", Some("http://127.0.0.1:40123/callback"), false).await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("discovery entered");
        let second = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap_err();
        assert!(matches!(second, FlowError::InProgress(_)), "{second:?}");
        assert_eq!(flows.lock().len(), 1, "exactly one reserved flow");
        release.notify_one();
        let started = first.await.unwrap().unwrap();
        assert_eq!(flows.lock().len(), 1);
        assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
    }

    #[test]
    fn oauth_terminal_flows_are_retained_by_count_not_expiry() {
        fn flow(status: FlowStatus, expires_at: i64, seq: u64) -> PendingFlow {
            PendingFlow {
                server_name: "files".to_owned(),
                resource: String::new(),
                client_id: String::new(),
                client_secret: None,
                token_endpoint: String::new(),
                redirect_uri: String::new(),
                verifier: String::new(),
                expected_state: String::new(),
                auth_url: "http://127.0.0.1/authorize".to_owned(),
                issuer: String::new(),
                credential_snapshot: crate::mcp_store::CredentialSnapshot {
                    url: String::new(),
                    token: None,
                    env_token: false,
                    enabled: true,
                    authorization_header: None,
                },
                replace: false,
                expires_at,
                status,
                error: None,
                consumed: true,
                attempts: 0,
                seq,
            }
        }
        let flows = Flows::default();
        {
            let mut held = flows.lock();
            for i in 0..20 {
                held.insert(format!("s{i}"), flow(FlowStatus::Authorized, 100, i));
            }
        }
        // Long past their pending expiry, the most recent terminal flows
        // still poll as approved instead of flipping to not-found.
        flows.purge(10_000);
        assert_eq!(flows.lock().len(), MAX_TERMINAL_FLOWS);
        let newest = flows.poll_at("s19", "files", 10_000);
        assert_eq!(newest.status, "approved", "{newest:?}");
        assert_eq!(newest.auth_url, None);
        let evicted = flows.poll_at("s0", "files", 10_000);
        assert_eq!(evicted.status, "error");
        assert!(
            evicted.error_message.as_deref().is_some_and(|m| m.contains("not found or expired")),
            "{evicted:?}"
        );
        // Expired pending flows are still purged outright.
        flows.lock().insert("pending-old".to_owned(), flow(FlowStatus::Pending, 100, 99));
        flows.purge(10_000);
        assert_eq!(flows.poll_at("pending-old", "files", 10_000).status, "error");
        assert_eq!(flows.lock().len(), MAX_TERMINAL_FLOWS);
    }

    #[tokio::test]
    async fn oauth_start_refuses_credential_clobber_unless_replace() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        let root = data.path();
        crate::connector::add_server(root, "stored", &format!("{base}/mcp"), std::collections::BTreeMap::new(), Some("existing-secret-value"), true).unwrap();
        crate::connector::add_server(root, "envsrc", &format!("{base}/mcp"), std::collections::BTreeMap::new(), None, true).unwrap();
        crate::mcp_store::mutate(root, || crate::connector::servers(root), |servers| {
            let entry = servers.iter_mut().find(|server| server.name == "envsrc").unwrap();
            entry.env_token = true;
            entry.token = None;
            Ok(())
        })
        .unwrap();
        crate::connector::add_server(root, "disabled", &format!("{base}/mcp"), std::collections::BTreeMap::new(), None, false).unwrap();
        let flows = Flows::default();
        let redirect = Some("http://127.0.0.1:40123/callback");
        for name in ["stored", "envsrc", "disabled"] {
            let refused = flows.start(root, name, redirect, false).await.unwrap_err();
            assert!(matches!(refused, FlowError::CredentialClobber), "{name}: {refused:?}");
            assert_eq!(
                refused.to_string(),
                "MCP server already has a credential or is disabled; pass replace=true to re-authorize",
                "{name}: static refusal message"
            );
            assert!(!refused.to_string().contains("existing-secret-value"), "{name}");
        }
        assert_eq!(flows.lock().len(), 0, "refused starts reserve no flow");
        // Explicit replace proceeds and completes the round trip.
        let started = flows.start(root, "stored", redirect, true).await.unwrap();
        let state = oauth_state(&started.auth_url);
        flows
            .callback(root, &started.session_id, "stored", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap();
        let stored = crate::connector::server(root, "stored").unwrap().unwrap();
        assert_eq!(crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap(), "oauth-access");
        for name in ["envsrc", "disabled"] {
            let started = flows.start(root, name, redirect, true).await.unwrap();
            assert_eq!(flows.poll(&started.session_id, name).status, "pending");
            assert!(flows.cancel(&started.session_id, name).ok);
        }
    }

    #[tokio::test]
    async fn oauth_callback_iss_mismatch_refuses_without_consuming() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        let state = oauth_state(&started.auth_url);
        let refused = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some("https://evil.example.com"))
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::IssMismatch), "{refused:?}");
        assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
        // Same origin but a different path is a different issuer: exact
        // `iss` binding refuses it without consuming the flow.
        let wrong_path = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some(&format!("{base}/some/path")))
            .await
            .unwrap_err();
        assert!(matches!(wrong_path, FlowError::IssMismatch), "{wrong_path:?}");
        assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
        // The exact discovered issuer (trailing slash normalized away)
        // completes the flow.
        flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some(&format!("{base}/")))
            .await
            .unwrap();
        assert_eq!(flows.poll(&started.session_id, "files").status, "approved");
    }

    #[tokio::test]
    async fn oauth_wrong_state_attempt_budget_fails_the_flow() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        let state = oauth_state(&started.auth_url);
        for attempt in 1..=MAX_CALLBACK_ATTEMPTS {
            let refused = flows
                .callback(data.path(), &started.session_id, "files", Some("code-1"), Some("wrong-state"), None, None)
                .await
                .unwrap_err();
            assert!(matches!(refused, FlowError::StateMismatch), "attempt {attempt}: {refused:?}");
            if attempt < MAX_CALLBACK_ATTEMPTS {
                assert_eq!(flows.poll(&started.session_id, "files").status, "pending", "attempt {attempt}");
            }
        }
        let snapshot = flows.poll(&started.session_id, "files");
        assert_eq!(snapshot.status, "error", "{snapshot:?}");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("state mismatch")), "{snapshot:?}");
        assert_eq!(snapshot.auth_url, None);
        let late = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap_err();
        assert!(matches!(late, FlowError::Ended), "{late:?}");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
    }

    #[tokio::test]
    async fn oauth_provider_error_consumes_and_fails_the_flow() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let redirect = Some("http://127.0.0.1:40123/callback");

        let started = flows.start(data.path(), "files", redirect, false).await.unwrap();
        let state = oauth_state(&started.auth_url);
        // A provider error carrying a wrong state does not consume the flow.
        let refused = flows
            .callback(data.path(), &started.session_id, "files", None, Some("wrong-state"), Some("access_denied"), None)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::StateMismatch), "{refused:?}");
        assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
        // With the matching state it consumes and fails the flow.
        let failed = flows
            .callback(data.path(), &started.session_id, "files", None, Some(&state), Some("access_denied"), None)
            .await
            .unwrap_err();
        assert!(matches!(failed, FlowError::ProviderError(_)), "{failed:?}");
        let snapshot = flows.poll(&started.session_id, "files");
        assert_eq!(snapshot.status, "error", "{snapshot:?}");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("access_denied")), "{snapshot:?}");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());

        // And with no state supplied at all.
        let started = flows.start(data.path(), "files", redirect, false).await.unwrap();
        let failed = flows
            .callback(data.path(), &started.session_id, "files", None, None, Some("access_denied"), None)
            .await
            .unwrap_err();
        assert!(matches!(failed, FlowError::ProviderError(_)), "{failed:?}");
        assert_eq!(flows.poll(&started.session_id, "files").status, "error");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
    }

    #[tokio::test]
    async fn oauth_token_request_sends_no_secret_when_none_registered() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, exchanges) = oauth_stub_provider_with_secret(false).await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        let state = oauth_state(&started.auth_url);
        flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap();
        let bodies = exchanges.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert!(bodies[0].contains("grant_type=authorization_code"), "{}", bodies[0]);
        assert!(!bodies[0].contains("client_secret"), "no secret may be sent: {}", bodies[0]);
        assert!(!bodies[0].contains("token_endpoint_auth_method"), "{}", bodies[0]);
    }

    #[tokio::test]
    async fn oauth_token_the_store_would_refuse_fails_at_finalize() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        // The token endpoint issues a credential normalization rejects:
        // finalize must fail the flow, never authorize or persist it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
            .route("/token", post(|| async { Json(json!({"access_token":"Bearer","expires_in":3600})) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        let state = oauth_state(&started.auth_url);
        let refused = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::PersistFailed), "{refused:?}");
        let snapshot = flows.poll(&started.session_id, "files");
        assert_eq!(snapshot.status, "error", "{snapshot:?}");
        assert!(
            snapshot.error_message.as_deref().is_some_and(|m| m.contains("could not be saved")),
            "{snapshot:?}"
        );
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
    }

    #[tokio::test]
    async fn oauth_header_only_credential_is_refused_without_replace_and_never_clobbered() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        let root = data.path();
        // Authorization-header-only credentials: a Basic header and a
        // Bearer template. Neither has a stored/env token, yet both
        // present a credential (`auth() == "bearer"`) the persist step
        // would strip, so start must refuse without `replace`.
        for (name, header) in [
            ("basic", "Basic basic-secret"),
            ("template", "Bearer ${MERCURY_TEST_TOKEN}"),
        ] {
            let headers = std::collections::BTreeMap::from([( "authorization".to_owned(), header.to_owned())]);
            crate::connector::add_server(root, name, &format!("{base}/mcp"), headers, None, true).unwrap();
            let stored = crate::connector::server(root, name).unwrap().unwrap();
            assert!(!stored.has_token() && !stored.env_token, "{name} has no token credential");
            assert_eq!(stored.auth(), "bearer", "{name} presents a header credential");
            let flows = Flows::default();
            let refused = flows
                .start(root, name, Some("http://127.0.0.1:40123/callback"), false)
                .await
                .unwrap_err();
            assert!(matches!(refused, FlowError::CredentialClobber), "{name}: {refused:?}");
            assert_eq!(flows.lock().len(), 0, "{name}: refused starts reserve no flow");
            // The header survived the refused start untouched.
            let after = crate::connector::server(root, name).unwrap().unwrap();
            assert_eq!(
                crate::secret::unseal(&after.headers["authorization"]).unwrap(),
                header,
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn oauth_credential_installed_mid_flow_is_not_clobbered_by_callback() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, _exchanges) = oauth_stub_provider().await;
        let root = data.path();
        oauth_named_server(root, &format!("{base}/mcp"));
        crate::connector::add_server(root, "header2", &format!("{base}/mcp"), std::collections::BTreeMap::new(), None, true).unwrap();
        let flows = Flows::default();
        let redirect = Some("http://127.0.0.1:40123/callback");

        // A token installed at the same URL after start survives the
        // callback: the snapshot CAS refuses the stale persist.
        let started = flows.start(root, "files", redirect, false).await.unwrap();
        let state = oauth_state(&started.auth_url);
        crate::connector::set_server_api_key(root, "files", "installed-mid-flow").unwrap();
        let refused = flows
            .callback(root, &started.session_id, "files", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::ServerChanged), "{refused:?}");
        let stored = crate::connector::server(root, "files").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap(),
            "installed-mid-flow",
            "the mid-flow credential must not be clobbered"
        );
        assert_eq!(flows.poll(&started.session_id, "files").status, "error");

        // Same for an Authorization header installed mid-flow.
        let started = flows.start(root, "header2", redirect, false).await.unwrap();
        let state = oauth_state(&started.auth_url);
        crate::mcp_store::mutate(root, || crate::connector::servers(root), |servers| {
            let entry = servers.iter_mut().find(|server| server.name == "header2").unwrap();
            entry.headers.insert("authorization".to_owned(), "Basic mid-flow-secret".to_owned());
            Ok(())
        })
        .unwrap();
        let refused = flows
            .callback(root, &started.session_id, "header2", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::ServerChanged), "{refused:?}");
        let stored = crate::connector::server(root, "header2").unwrap().unwrap();
        assert!(!stored.has_token(), "no OAuth token may replace the mid-flow header");
        assert_eq!(
            crate::secret::unseal(&stored.headers["authorization"]).unwrap(),
            "Basic mid-flow-secret",
            "the mid-flow header must not be stripped by the stale persist"
        );
    }

    #[test]
    fn oauth_loopback_classification_is_unified() {
        // `https()` (point-of-use scheme gate) and the client redirect
        // validation share the one loopback definition.
        for url in [
            "http://127.0.0.1:9999/token",
            "http://[::1]:9999/token",
            "http://localhost:9999/token",
            "http://app.localhost:9999/token",
            "http://[::ffff:127.0.0.1]:9999/token",
        ] {
            assert!(https(url).is_ok(), "{url} must be accepted as loopback");
        }
        for url in ["ftp://127.0.0.1/token", "http://[::ffff:10.0.0.1]/token"] {
            assert!(https(url).is_err(), "{url} must be refused");
        }
        assert_eq!(
            validated_client_redirect("http://[::1]:40123/callback").unwrap(),
            "http://[::1]:40123/callback"
        );
        assert!(validated_client_redirect("http://[::ffff:10.0.0.1]:40123/callback").is_err());
    }

    #[tokio::test]
    async fn oauth_dns_steering_to_non_public_addresses_is_refused() {
        use std::net::IpAddr;
        let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
        let targets = vec![Url::parse("https://sneaky.example.com/token").unwrap()];
        let loopback: Vec<IpAddr> = vec![IpAddr::from([127, 0, 0, 1])];
        let refused = validate_dns_targets(&targets, &configured, |_host: String, _port: u16| {
            let loopback = loopback.clone();
            async move { Ok(loopback) }
        })
        .await;
        assert!(refused.is_err(), "a hostname resolving to 127.0.0.1 must be refused");
        let mapped: Vec<IpAddr> =
            vec!["::ffff:127.0.0.1".parse().unwrap(), IpAddr::from([8, 8, 8, 8])];
        let refused = validate_dns_targets(&targets, &configured, |_host: String, _port: u16| {
            let mapped = mapped.clone();
            async move { Ok(mapped) }
        })
        .await;
        assert!(refused.is_err(), "any non-public address in the set refuses the host");
        let public: Vec<IpAddr> = vec![
            IpAddr::from([93, 184, 216, 34]),
            "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap(),
        ];
        validate_dns_targets(&targets, &configured, |_host: String, _port: u16| {
            let public = public.clone();
            async move { Ok(public) }
        })
        .await
        .unwrap();
        // Mapped/ULA/link-local literals classify non-public directly.
        for literal in [
            "https://[::ffff:127.0.0.1]/token",
            "https://[::ffff:10.0.0.1]/token",
            "https://[fd00::1]/token",
            "https://[fe80::1]/token",
            "https://[2001:db8::1]/token",
        ] {
            assert!(
                host_is_non_public(&Url::parse(literal).unwrap()),
                "{literal} must be non-public"
            );
        }
        assert!(!host_is_non_public(&Url::parse("https://[::ffff:8.8.8.8]/token").unwrap()));
        // A loopback-configured server keeps its allowance: the resolver
        // is never consulted.
        let local = Url::parse("http://127.0.0.1:1234/mcp").unwrap();
        validate_dns_targets(&targets, &local, |_host: String, _port: u16| async move {
            std::result::Result::<Vec<IpAddr>, anyhow::Error>::Err(anyhow::anyhow!("must not be called"))
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn oauth_cancel_during_atomic_persist_cannot_split_token_and_status() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let (base, exchanges) = oauth_stub_provider().await;
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = std::sync::Arc::new(Flows::default());
        let started = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap();
        let state = oauth_state(&started.auth_url);
        // Hold the store lock so the callback's persist blocks inside
        // the CAS while holding the Flows lock.
        let store_lock = crate::mcp_store::lock_store(data.path()).unwrap();
        let root = data.path().to_owned();
        let session_id = started.session_id.clone();
        let exchanging = {
            let flows = flows.clone();
            let state = state.clone();
            tokio::spawn(async move {
                flows
                    .callback(&root, &session_id, "files", Some("code-1"), Some(&state), None, None)
                    .await
            })
        };
        // Wait until the token endpoint answered, then let the callback
        // reach the blocked persist.
        for _ in 0..200 {
            if exchanges.lock().unwrap().len() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel_flows = flows.clone();
        let cancel_session = started.session_id.clone();
        std::thread::spawn(move || {
            let outcome = cancel_flows.cancel(&cancel_session, "files");
            let _ = tx.send((outcome.ok, outcome.status.map(str::to_owned)));
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            rx.try_recv().is_err(),
            "cancel must block on the atomic persist instead of racing it"
        );
        drop(store_lock);
        let result = exchanging.await.unwrap();
        assert!(result.is_ok(), "{result:?}");
        let (ok, status) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(ok && status.as_deref() == Some("approved"), "cancel observes the authorized flow");
        let stored = crate::connector::server(data.path(), "files").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap(),
            "oauth-access",
            "token stored and poll approved must agree"
        );
        assert_eq!(flows.poll(&started.session_id, "files").status, "approved");
    }

    #[tokio::test]
    async fn oauth_exchange_crossing_expiry_finalizes_expired_without_persisting() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
            .route("/token", post({
                let entered = entered.clone();
                let release = release.clone();
                move |_body: String| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Json(json!({"access_token":"oauth-access","expires_in":3600}))
                    }
                }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = std::sync::Arc::new(Flows::default());
        // Flow expires at 1000 + TTL; the callback enters at 1899 and
        // the gated exchange runs past the boundary.
        let started = flows.start_at(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false, 1_000).await.unwrap();
        let state = oauth_state(&started.auth_url);
        let root = data.path().to_owned();
        let session_id = started.session_id.clone();
        let exchanging = {
            let flows = flows.clone();
            tokio::spawn(async move {
                flows
                    .callback_at(&root, &session_id, "files", Some("code-1"), Some(&state), None, None, 1_000 + FLOW_TTL_SECONDS - 1)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("token endpoint entered");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        release.notify_one();
        let result = exchanging.await.unwrap();
        assert!(matches!(result, Err(FlowError::Expired)), "{result:?}");
        assert!(
            !crate::connector::server(data.path(), "files").unwrap().unwrap().has_token(),
            "an exchange finalized after expiry must not persist"
        );
        let snapshot = flows.poll_at(&started.session_id, "files", 1_000 + FLOW_TTL_SECONDS + 5);
        assert_eq!(snapshot.status, "error", "{snapshot:?}");
        assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("expired")), "{snapshot:?}");
    }

    #[tokio::test]
    async fn oauth_oversized_bodies_are_refused_without_unbounded_reads() {
        // The capped reader itself: a declared-oversized body is
        // refused up front.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let huge = "x".repeat(MAX_OAUTH_JSON_BYTES + 1);
        let small_huge = huge.clone();
        let app = Router::new()
            .route("/huge", get(move || { let h = small_huge.clone(); async move { h } }))
            .route("/small", get(|| async { Json(json!({"ok": true})) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let http = client().unwrap();
        let response = http.get(format!("{base}/huge")).send().await.unwrap();
        let error = json_capped(response).await.unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
        let response = http.get(format!("{base}/small")).send().await.unwrap();
        assert_eq!(json_capped(response).await.unwrap()["ok"], true);

        // End to end: an oversized token body fails the exchange and
        // persists nothing.
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base2 = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let huge2 = "x".repeat(MAX_OAUTH_JSON_BYTES + 1);
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base2.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base2.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
            .route("/token", post(move || { let h = huge2.clone(); async move { h } }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base2}/mcp"));
        let flows = Flows::default();
        let started = flows.start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false).await.unwrap();
        let state = oauth_state(&started.auth_url);
        let refused = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::ExchangeFailed), "{refused:?}");
        assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
    }

    #[tokio::test]
    async fn oauth_oversized_discovery_body_is_refused() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let huge = "x".repeat(MAX_OAUTH_JSON_BYTES + 1);
        let app = Router::new().route(
            "/.well-known/oauth-protected-resource/mcp",
            get(move || { let h = huge.clone(); async move { h } }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let refused = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::Discovery(_)), "{refused:?}");
        assert_eq!(flows.lock().len(), 0, "a refused start reserves no flow");
    }

    #[tokio::test]
    async fn oauth_metadata_issuer_mismatch_is_refused() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move {
                Json(json!({"issuer":format!("{i}/elsewhere"),"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")}))
            } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = Flows::default();
        let refused = flows
            .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, FlowError::Discovery(ref message) if message.contains("issuer")),
            "{refused:?}"
        );
        assert_eq!(flows.lock().len(), 0);
    }

    #[tokio::test]
    async fn oauth_dropped_start_releases_the_reserved_placeholder() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get({
                let i = base.clone();
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let i = i.clone();
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Json(json!({"authorization_servers":[i]}))
                    }
                }
            }))
            .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
            .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        oauth_named_server(data.path(), &format!("{base}/mcp"));
        let flows = std::sync::Arc::new(Flows::default());
        let first = {
            let flows = flows.clone();
            let root = data.path().to_owned();
            tokio::spawn(async move {
                flows.start(&root, "files", Some("http://127.0.0.1:40123/callback"), false).await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("discovery entered");
        assert_eq!(flows.lock().len(), 1, "the Starting placeholder is reserved");
        first.abort();
        // The dropped start future's guard removes the placeholder.
        for _ in 0..200 {
            if flows.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(flows.lock().len(), 0, "a dropped start must not leak its reservation");
        release.notify_one();
        let second = {
            let flows = flows.clone();
            let root = data.path().to_owned();
            tokio::spawn(async move {
                flows.start(&root, "files", Some("http://127.0.0.1:40123/callback"), false).await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("second discovery entered");
        release.notify_one();
        let started = second.await.unwrap().unwrap();
        assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
    }

    #[test]
    fn oauth_entry_points_purge_expired_flows_and_terminal_flows_drop_secrets() {
        fn flow(status: FlowStatus, expires_at: i64, seq: u64) -> PendingFlow {
            PendingFlow {
                server_name: "files".to_owned(),
                resource: String::new(),
                client_id: "c-1".to_owned(),
                client_secret: Some("client-secret".to_owned()),
                token_endpoint: "https://auth.example.com/token".to_owned(),
                redirect_uri: String::new(),
                verifier: "verifier-secret".to_owned(),
                expected_state: "state-secret".to_owned(),
                auth_url: "https://auth.example.com/authorize?state=state-secret".to_owned(),
                issuer: String::new(),
                credential_snapshot: crate::mcp_store::CredentialSnapshot {
                    url: String::new(),
                    token: Some("sealed-token".to_owned()),
                    env_token: false,
                    enabled: true,
                    authorization_header: Some("sealed-header".to_owned()),
                },
                replace: false,
                expires_at,
                status,
                error: None,
                consumed: false,
                attempts: 0,
                seq,
            }
        }
        let flows = Flows::default();
        {
            let mut held = flows.lock();
            held.insert("old".to_owned(), flow(FlowStatus::Pending, 100, 1));
            held.insert("live".to_owned(), flow(FlowStatus::Pending, 10_000, 2));
        }
        // Polling the live flow purges the expired bystander (entry-point
        // purge), without touching the polled flow itself.
        assert_eq!(flows.poll_at("live", "files", 5_000).status, "pending");
        assert!(!flows.lock().contains_key("old"), "expired flow purged on poll entry");
        // Cancelling drops the authorization URL and held secrets.
        let outcome = flows.cancel_at("live", "files", 5_001);
        assert!(outcome.ok);
        let held = flows.lock();
        let cancelled = held.get("live").unwrap();
        assert!(cancelled.auth_url.is_empty(), "terminal flows retain no auth URL");
        assert!(cancelled.verifier.is_empty() && cancelled.expected_state.is_empty());
        assert!(cancelled.client_secret.is_none());
        assert!(cancelled.credential_snapshot.token.is_none());
        assert!(cancelled.credential_snapshot.authorization_header.is_none());
    }

    mod reqwest { pub fn blocking_get(url: &str) -> std::io::Result<()> {
        use std::io::{Read, Write};
        let u = ::reqwest::Url::parse(url).unwrap();
        let mut s = std::net::TcpStream::connect((u.host_str().unwrap(), u.port().unwrap()))?;
        write!(s, "GET {}?{} HTTP/1.1\r\nHost: x\r\n\r\n", u.path(), u.query().unwrap_or(""))?;
        let mut out = String::new(); let _ = s.read_to_string(&mut out); Ok(())
    } }
}
