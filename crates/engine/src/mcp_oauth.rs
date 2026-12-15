//! MCP OAuth 2.1 for plugin servers that require sign-in (tools/mcp_oauth.py):
//! protected-resource and authorization-server discovery, dynamic client
//! registration, an authorization-code + PKCE browser sign-in with a loopback
//! callback, and refresh. Tokens live beside the plugin's data (0600).
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::{io::{Read, Write}, net::TcpListener, path::{Path, PathBuf}, time::Duration};

mod ssrf;
use ssrf::*;

#[cfg(test)]
mod ssrf_tests;

fn client() -> Result<Client> {
    Ok(Client::builder().timeout(Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none())
        .no_proxy().dns_resolver(std::sync::Arc::new(OAuthDns))
        .user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION"))).build()?)
}
fn now() -> i64 { chrono::Utc::now().timestamp() }
fn expires_at(tokens: &Value) -> Result<i64> {
    now().checked_add(tokens["expires_in"].as_i64().unwrap_or(3600)).context("Invalid OAuth expiry")
}
pub fn random(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf).expect("system RNG");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}
pub fn s256(v: &str) -> String { base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, v.as_bytes())) }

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

/// Aggregate budget for all discovery candidates of one sign-in. The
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
            tokio::time::timeout(remaining(deadline)?, validate_dns_real(std::slice::from_ref(&discovered), server)).await??;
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
            tokio::time::timeout(remaining(deadline)?, validate_dns_real(&targets, server)).await??;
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

/// Browser sign-in for one server. Blocks until the callback arrives (5 min) or fails.
pub async fn sign_in(data: &Path, server: &str, url: &str, open: impl Fn(&str)) -> Result<()> {
    let client = client()?;
    let server_url = https(url)?;
    // One aggregate deadline bounds discovery and registration. The
    // token exchange has a separate deadline after user interaction.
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
    save(&path, &json!({"access_token":access,"refresh_token":tokens["refresh_token"],"expires_at":expires_at(&tokens)?,
        "authorization_id":random(24),"client_id":client_id,"token_endpoint":token_endpoint.as_str(),"resource":server_url.as_str()}))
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
    if is_loopback_url(&endpoint) {
        let configured = https(state["resource"].as_str().context("Missing OAuth resource for loopback refresh")?)?;
        ensure!(
            is_loopback_url(&configured),
            "Public OAuth grants cannot refresh through loopback"
        );
    }
    let response = client()?.post(endpoint.as_str()).form(&[("grant_type", "refresh_token"), ("refresh_token", refresh.as_str()),
        ("client_id", state["client_id"].as_str().unwrap_or_default()), ("resource", state["resource"].as_str().unwrap_or_default())]).send().await?;
    if !response.status().is_success() { return Ok(None); }
    let tokens: Value = json_capped(response).await?;
    // A reply without a token leaves the saved refresh token to be tried again next time.
    if !tokens["access_token"].is_string() { return Ok(None); }
    state["access_token"] = tokens["access_token"].clone();
    if tokens["refresh_token"].is_string() { state["refresh_token"] = tokens["refresh_token"].clone(); }
    state["expires_at"] = json!(expires_at(&tokens)?);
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
    #[test]
    fn token_lifetime_must_fit_the_clock() {
        assert!(expires_at(&json!({"expires_in":i64::MAX})).is_err());
        let start = now();
        let deadline = expires_at(&json!({})).unwrap();
        assert!((start + 3600..=now() + 3600).contains(&deadline));
    }

    #[tokio::test]
    async fn discovers_registers_signs_in_and_refreshes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://mcp.localhost:{}", listener.local_addr().unwrap().port());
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
        let original: Value = serde_json::from_str(&crate::secret::unseal(&std::fs::read_to_string(&path).unwrap()).unwrap()).unwrap();
        let grant = authorization(data.path(), "srv").await.unwrap().unwrap();
        assert_eq!(grant.bearer, "fresh", "an expired token is refreshed");
        let refreshed: Value = serde_json::from_str(&crate::secret::unseal(&std::fs::read_to_string(&path).unwrap()).unwrap()).unwrap();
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
            "client_id": "c-1", "token_endpoint": format!("{base}/token"), "resource": format!("{base}/mcp")})).unwrap();
        assert_eq!(token(data.path(), "srv").await.unwrap(), None);
        assert_eq!(token(data.path(), "srv").await.unwrap().as_deref(), Some("fresh"), "the refresh token was kept and tried again");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn a_public_grant_refuses_loopback_before_refreshing() {
        let profile = tempfile::tempdir().unwrap();
        let path = token_path(profile.path(), "srv");
        save(&path, &json!({
            "refresh_token": "fixture",
            "expires_at": 0,
            "token_endpoint": "http://127.0.0.1:1/token",
            "resource": "https://mcp.example/mcp"
        })).unwrap();
        let error = authorization(profile.path(), "srv").await.err().expect("public grant must be refused");
        assert!(error.to_string().contains("cannot refresh through loopback"), "{error}");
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
        save(&token_path(data.path(), "fixture"), &json!({"refresh_token":"old","expires_at":0,"token_endpoint":url,"client_id":"fixture","resource":url})).unwrap();
        let (first, second) = tokio::join!(token(data.path(), "fixture"), token(data.path(), "fixture"));
        assert_eq!(first.unwrap().as_deref(), Some("fresh"));
        assert_eq!(second.unwrap().as_deref(), Some("fresh"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    mod reqwest { pub fn blocking_get(url: &str) -> std::io::Result<()> {
        use std::io::{Read, Write};
        let u = ::reqwest::Url::parse(url).unwrap();
        let mut s = std::net::TcpStream::connect((u.host_str().unwrap(), u.port().unwrap()))?;
        write!(s, "GET {}?{} HTTP/1.1\r\nHost: x\r\n\r\n", u.path(), u.query().unwrap_or(""))?;
        let mut out = String::new(); let _ = s.read_to_string(&mut out); Ok(())
    } }
}
