//! Nous Portal device authorization and inference credentials, independent of the Python CLI.
use crate::{CancellationToken, Config, Session};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use fs2::FileExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs::File, io::Write, path::{Path, PathBuf}, time::Duration};
use tempfile::NamedTempFile;
use tokio::time::{Instant, sleep};

pub const INFERENCE: &str = "https://inference-api.nousresearch.com/v1";
pub const WELCOME: &str = "https://welcome-api.nousresearch.com/v1";
pub const AUTO_MODEL: &str = "auto";
const PORTAL: &str = "https://portal.nousresearch.com";
const PORTAL_HOST: &str = "portal.nousresearch.com";
const CLIENT_ID: &str = "hermes-cli";
const SCOPE: &str = "inference:invoke";

fn client() -> Result<Client> { Ok(Client::builder().user_agent(concat!("Mercury/",env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none()).build()?) }

fn inference_url(value: &str) -> Result<&str> {
    let value = value.trim_end_matches('/');
    ensure!([INFERENCE, WELCOME].contains(&value), "Unrecognized Nous inference endpoint");
    Ok(value)
}

pub fn is_portal(base: &str) -> bool { inference_url(base).is_ok() }

#[derive(Serialize, Deserialize)]
struct Tokens {
    access_token: String,
    #[serde(default)] refresh_token: Option<String>,
    #[serde(default)] grant: Option<String>,
    inference_base_url: String,
    expires_at: i64,
    scope: String,
}
impl Tokens {
    fn grant(&self) -> String {
        crate::provider::grant_identity(self.grant.as_deref(), &self.access_token, self.refresh_token.as_deref())
    }
    fn usable(&self) -> bool {
        !self.access_token.is_empty() && self.expires_at > Utc::now().timestamp() + 60
            && self.scope.split_whitespace().any(|s| s == SCOPE) && is_portal(&self.inference_base_url)
    }
}

fn store_path() -> Result<PathBuf> { Ok(Session::default_dir()?.join("portal-oauth.json")) }
fn read_own(path: &Path) -> Result<Option<Tokens>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&crate::secret::unseal(text.trim())?).context("Could not read the desktop Portal session")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into())
    }
}
fn cli_session() -> Option<Tokens> { cli_session_at(store_path().ok()?.parent()?.to_owned()) }

fn cli_session_at(dir: PathBuf) -> Option<Tokens> {
    // A desktop disconnect never signs another installation out or silently
    // borrows that installation's account again.
    if dir.join("portal-disconnected").exists() { return None; }
    let home = std::env::var_os("HERMES_HOME").map(PathBuf::from).or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".hermes")))?;
    let store: Value = serde_json::from_reader(File::open(home.join("auth.json")).ok()?).ok()?;
    let state = store.pointer("/providers/nous")?;
    if state.get("portal_base_url").and_then(Value::as_str).is_some_and(|url| url.trim_end_matches('/') != PORTAL) { return None; }
    // Only borrow a currently valid access token. The CLI retains ownership of its rotating refresh token.
    let token = Tokens { access_token:state["access_token"].as_str()?.into(), refresh_token:None, grant:None,
        inference_base_url:inference_url(state["inference_base_url"].as_str()?).ok()?.into(),
        expires_at:chrono::DateTime::parse_from_rfc3339(state["expires_at"].as_str()?).ok()?.timestamp(),
        scope:state["scope"].as_str()?.into() };
    token.usable().then_some(token)
}
pub fn is_available() -> bool {
    match store_path().and_then(|path|read_own(&path)) {
        Ok(Some(t)) => t.usable() || (t.refresh_token.as_ref().is_some_and(|value|!value.is_empty()) && t.scope.split_whitespace().any(|scope|scope==SCOPE) && is_portal(&t.inference_base_url)),
        Ok(None) => cli_session().is_some(),
        Err(_) => false,
    }
}

/// The inference endpoint of a usable cached Portal session, without refreshing credentials.
pub fn current_inference_endpoint() -> Option<String> {
    let path = store_path().ok()?;
    let token = read_own(&path).ok()?.or_else(cli_session)?;
    token.usable().then_some(token.inference_base_url)
}

pub(crate) async fn lock(path: &Path) -> Result<File> {
    let parent = path.parent().context("Missing OAuth store directory")?;
    std::fs::create_dir_all(parent)?;
    let file = File::options().read(true).write(true).create(true).truncate(false).open(path.with_extension("lock"))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == fs2::lock_contended_error().kind() && Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
            Err(e) => return Err(e).context("Could not lock the Portal session")
        }
    }
}
fn save(path: &Path, tokens: &Tokens) -> Result<()> {
    let dir = path.parent().context("Missing OAuth store directory")?;
    let mut out = NamedTempFile::new_in(dir)?;
    out.write_all(crate::secret::seal(dir,&serde_json::to_string(tokens)?)?.as_bytes())?;
    out.flush()?;
    out.as_file().sync_all()?;
    out.persist(path).context("Could not save the Portal session")?;
    let marker=path.with_file_name("portal-disconnected");
    if marker.exists() { std::fs::remove_file(marker)?; }
    Ok(())
}

pub async fn disconnect() -> Result<()> {
    let path=store_path()?;let _guard=lock(&path).await?;
    let mut marker=NamedTempFile::new_in(path.parent().context("Missing OAuth store directory")?)?;
    marker.write_all(b"Desktop account disconnected\n")?;marker.as_file().sync_all()?;
    marker.persist(path.with_file_name("portal-disconnected"))?;
    match std::fs::remove_file(path) { Ok(())=>Ok(()),Err(error) if error.kind()==std::io::ErrorKind::NotFound=>Ok(()),Err(error)=>Err(error.into()) }
}

pub(crate) async fn catalog_credentials(mut config:Config)->Result<Config> {
    if is_portal(&config.base_url) && config.api_key.is_empty() {
        let token=credentials().await?;config.base_url=token.inference_base_url;config.api_key=token.access_token;
    }
    Ok(config)
}

fn decode(response: &Value, previous: Option<&Tokens>) -> Result<Tokens> {
    let scope = response["scope"].as_str().or(previous.map(|t| t.scope.as_str())).unwrap_or(SCOPE);
    ensure!(scope.split_whitespace().any(|s| s == SCOPE), "Nous has not granted inference permission");
    let token = Tokens {
        access_token:response["access_token"].as_str().filter(|s|!s.is_empty()).context("Portal returned no access token")?.into(),
        refresh_token:response["refresh_token"].as_str().map(str::to_owned).or_else(||previous.and_then(|p|p.refresh_token.clone())),
        grant:Some(previous.map_or_else(crate::provider::new_grant_identity, Tokens::grant)),
        scope:scope.into(),
        expires_at:Utc::now().timestamp()+response["expires_in"].as_i64().filter(|n| (1..=31_536_000).contains(n)).context("Invalid Portal token lifetime")?,
        inference_base_url:inference_url(response["inference_base_url"].as_str().or(previous.map(|p| p.inference_base_url.as_str())).unwrap_or(INFERENCE))?.into()
    };
    Ok(token)
}

pub(crate) async fn request_credential(expected_base: String) -> Result<crate::provider::RequestCredential> {
    let path = store_path()?;
    let (token, owned) = credential_tokens(&path).await?;
    ensure!(token.inference_base_url == expected_base, "The Portal inference endpoint changed after the request route was bound");
    Ok(credential_from_tokens(path, token, owned))
}

fn credential_from_tokens(path: PathBuf, token: Tokens, owned: bool) -> crate::provider::RequestCredential {
    use crate::provider::RequestCredential;
    if !owned {
        return RequestCredential::borrowed(token.access_token);
    }
    let grant = token.grant();
    let base = token.inference_base_url;
    RequestCredential::managed(token.access_token, grant.clone(), move |failed| Box::pin(async move {
        recover_credential(&path, &base, &grant, &failed, renew_token).await
    }))
}

pub(crate) fn grant_for_token(expected_base: &str, key: &str) -> Option<String> {
    let tokens = read_own(&store_path().ok()?).ok()??;
    (tokens.inference_base_url == expected_base && tokens.access_token == key).then(|| tokens.grant())
}

async fn credentials() -> Result<Tokens> {
    Ok(credential_tokens(&store_path()?).await?.0)
}

async fn credential_tokens(path: &Path) -> Result<(Tokens, bool)> {
    let _guard = lock(path).await?;
    let Some(prev) = read_own(path)? else {
        if let Some(token) = cli_session() { return Ok((token, false)); }
        drop(_guard);
        // The free tier is the last rung: any account sign-in above beats it.
        let (access_token, inference_base_url) = crate::free_tier::FreeTier::local()?.inference().await?
            .context("Sign in with Nous Portal in Provider settings")?;
        let token = Tokens {
            access_token,
            refresh_token: None,
            grant: None,
            inference_base_url,
            expires_at: Utc::now().timestamp() + 120,
            scope: SCOPE.into(),
        };
        return Ok((token, false));
    };
    if prev.usable() { return Ok((prev, true)); }
    let token = renew_token(prev).await?;
    save(path, &token)?;
    Ok((token, true))
}

async fn recover_credential<F, Fut>(path: &Path, expected_base: &str, grant: &str, failed: &str, refresh: F) -> Result<Option<String>>
where
    F: FnOnce(Tokens) -> Fut,
    Fut: std::future::Future<Output = Result<Tokens>>,
{
    let _guard = lock(path).await?;
    let Some(previous) = read_own(path)?.filter(|tokens| {
        tokens.grant() == grant && tokens.inference_base_url == expected_base
    }) else {
        return Ok(None);
    };
    if previous.access_token != failed {
        return Ok(previous.usable().then_some(previous.access_token));
    }
    if previous.refresh_token.as_deref().is_none_or(str::is_empty) {
        return Ok(None);
    }
    let token = refresh(previous).await?;
    save(path, &token)?;
    Ok((token.inference_base_url == expected_base && token.access_token != failed)
        .then_some(token.access_token))
}

async fn renew_token(prev: Tokens) -> Result<Tokens> {
    let refresh = prev.refresh_token.as_deref().context("The Portal session has expired. Sign in again")?;
    let response = client()?.post(format!("{PORTAL}/api/oauth/token")).form(&[
        ("grant_type","refresh_token"),("client_id",CLIENT_ID),("refresh_token",refresh)
    ]).send().await.context("Could not refresh the Portal session")?;
    ensure!(response.status().is_success(),"Nous token refresh returned HTTP {}. Sign in again if the session expired",response.status());
    decode(&response.json().await?, Some(&prev))
}

#[derive(Clone)]
pub struct DeviceLogin {
    pub verification_url: String,
    pub user_code: String,
    device_code: String,
    expires: Instant,
    interval: u64,
}
impl std::fmt::Debug for DeviceLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("DeviceLogin([private])") }
}

pub async fn begin_login() -> Result<DeviceLogin> {
    let response = client()?.post(format!("{PORTAL}/api/oauth/device/code")).form(&[("client_id",CLIENT_ID),("scope",SCOPE)]).send().await?;
    ensure!(response.status().is_success(),"Nous sign-in returned HTTP {}",response.status());
    let body: Value = response.json().await?;
    let url = reqwest::Url::parse(body["verification_uri_complete"].as_str().or_else(||body["verification_uri"].as_str()).context("Missing Nous verification URL")?)?;
    ensure!(url.origin().ascii_serialization() == PORTAL && url.username().is_empty() && url.password().is_none(),"Unexpected OAuth verification origin");
    Ok(DeviceLogin { verification_url:url.to_string(), user_code:body["user_code"].as_str().context("Missing user code")?.into(),
        device_code:body["device_code"].as_str().context("Missing device code")?.into(), expires:Instant::now()+Duration::from_secs(body["expires_in"].as_u64().unwrap_or(600).min(3600)),
        interval:body["interval"].as_u64().unwrap_or(5).clamp(1,60) })
}

impl DeviceLogin {
    pub async fn finish(self, cancel: CancellationToken) -> Result<()> {
        tokio::select! {
            _ = cancel.cancelled() => bail!("Sign-in cancelled"),
            result = tokio::time::timeout_at(self.expires,self.poll()) => result.context("Nous sign-in code expired")?,
        }
    }
    async fn poll(&self) -> Result<()> {
        let client = client()?;
        let mut interval = self.interval;
        loop {
            sleep(Duration::from_secs(interval)).await;
            let response = client.post(format!("{PORTAL}/api/oauth/token")).form(&[("grant_type","urn:ietf:params:oauth:grant-type:device_code"),("client_id",CLIENT_ID),("device_code",self.device_code.as_str())]).send().await?;
            let status = response.status();
            if status.as_u16() == 429 || status.is_server_error() {
                interval = (interval + 5).min(60); continue;
            }
            let body: Value = response.json().await?;
            if status.is_success() {
                let token = decode(&body,None)?;
                let path = store_path()?;
                let _guard = lock(&path).await?;
                save(&path,&token)?;
                // The account replaces the free tier; the claim marker keeps it from returning.
                return crate::free_tier::FreeTier::local()?.forget();
            }
            match body["error"].as_str() {
                Some("authorization_pending") => (),
                Some("slow_down") => interval = (interval + 5).min(60),
                Some("access_denied") => bail!("Nous sign-in was declined"),
                Some("expired_token") => bail!("Nous sign-in code expired"),
                _ => bail!("Nous sign-in returned HTTP {status}"),
            }
        }
    }
}

pub(crate) async fn resolve(mut config: Config) -> Result<Config> {
    if !is_portal(&config.base_url) || !config.api_key.is_empty() { return Ok(config); }
    let path = store_path()?;
    let (token, owned) = credential_tokens(&path).await?;
    config.base_url.clone_from(&token.inference_base_url);
    // The welcome host serves exactly one model, whatever the profile names.
    if config.base_url == WELCOME { config.model = crate::free_tier::MODEL.into(); }
    if config.model != AUTO_MODEL {
        config.api_key = token.access_token;
        return Ok(config);
    }
    let client = client()?;
    let catalog = format!("{}/models", config.base_url);
    let (response, key) = crate::provider::Provider::portal_catalog_request(
        credential_from_tokens(path, token, owned),
        |key| client.get(&catalog).bearer_auth(key),
    ).await?;
    let body: Value = response.json().await?;
    let models = body["data"].as_array().context("Nous returned no model catalog")?;
    let ids: Vec<_> = models.iter().filter_map(|m| m["id"].as_str()).collect();
    config.model = [if config.base_url == WELCOME { "nous/welcome" } else { "deepseek/deepseek-v4.1-flash" }, "deepseek/deepseek-v4-flash","openai/gpt-4.1-mini","nous/welcome"].into_iter()
        .find(|id| ids.contains(id)).or_else(||ids.iter().copied().find(|id| !id.to_lowercase().contains("hermes"))).context("No usable model in the Nous catalog")?.to_owned();
    config.api_key = key;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn portal_requests_identify_mercury_and_refuse_redirects() {
        crate::accounts::tests::check_oauth_client(client().unwrap()).await;
    }

    use serde_json::json;
    #[test] fn verifies_credential_destination_and_scope() {
        let good=json!({"access_token":"sample","refresh_token":"refresh","expires_in":3600,"scope":"inference:invoke","inference_base_url":WELCOME});
        let original=decode(&good,None).unwrap();
        assert!(original.usable());
        let mut bad=good.clone(); bad["inference_base_url"]=json!("https://welcome-api.nousresearch.com.example.com/v1");
        assert!(decode(&bad,None).is_err());
        let mut bad=good; bad["scope"]=json!("profile"); assert!(decode(&bad,None).is_err());
        let rotated=decode(&json!({"access_token":"new","expires_in":3600}),Some(&original)).unwrap();
        assert_eq!(rotated.refresh_token.as_deref(),Some("refresh"));
        assert_eq!(rotated.inference_base_url,WELCOME);
    }

    #[tokio::test]
    async fn cached_inference_endpoint_requires_a_usable_session() {
        if let Some(path) = std::env::var_os("MERCURY_PORTAL_ENDPOINT_FIXTURE") {
            let path = PathBuf::from(path).join("portal-oauth.json");
            let mut token = decode(&json!({"access_token":"fixture","expires_in":3600,
                "scope":SCOPE,"inference_base_url":INFERENCE}), None).unwrap();
            std::fs::write(&path, serde_json::to_vec(&token).unwrap()).unwrap();
            assert_eq!(current_inference_endpoint().as_deref(), Some(INFERENCE));
            let image_config = crate::petgen::portal_config().await.unwrap();
            assert_eq!(image_config.base_url, INFERENCE);
            assert_eq!(image_config.model, crate::petgen::DEFAULT_MODEL);
            assert_eq!(image_config.api_key, "fixture");

            token.inference_base_url = WELCOME.into();
            std::fs::write(&path, serde_json::to_vec(&token).unwrap()).unwrap();
            assert_eq!(current_inference_endpoint().as_deref(), Some(WELCOME));

            token.expires_at = 0;
            std::fs::write(path, serde_json::to_vec(&token).unwrap()).unwrap();
            assert_eq!(current_inference_endpoint(), None);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "portal::tests::cached_inference_endpoint_requires_a_usable_session"])
            .env("MERCURY_PORTAL_ENDPOINT_FIXTURE", dir.path())
            .env("MERCURY_DATA_DIR", dir.path())
            .env("HERMES_HOME", dir.path())
            .output().unwrap();
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{}", String::from_utf8_lossy(&result.stdout));
    }

    #[tokio::test]
    async fn renewal_may_update_the_portal_store_without_rebinding_the_failed_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("portal-oauth.json");
        let previous = decode(&json!({"access_token":"old","refresh_token":"refresh","expires_in":3600,
            "scope":SCOPE,"inference_base_url":WELCOME}), None).unwrap();
        let grant = previous.grant();
        save(&path, &previous).unwrap();
        let result = recover_credential(&path, WELCOME, &grant, "old", |old| async move {
            assert_eq!(old.access_token, "old");
            decode(&json!({"access_token":"new","expires_in":3600,"inference_base_url":INFERENCE}), Some(&old))
        }).await.unwrap();
        assert_eq!(result, None);
        let saved = read_own(&path).unwrap().unwrap();
        assert_eq!(saved.inference_base_url, INFERENCE);
        assert_eq!(saved.grant(), grant);
        let result = recover_credential(&path, WELCOME, &grant, "old", |_| async {
            panic!("refreshed a grant bound to a different endpoint")
        }).await.unwrap();
        assert_eq!(result, None);
    }
}

fn url_is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A configured Portal base override is usable only over https, or http on
/// a loopback host (local dev stubs), and never carries userinfo that could
/// disguise the real destination host.
fn valid_portal_base(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() || url.host_str().is_none() {
        return None;
    }
    if url.scheme() == "https" || (url.scheme() == "http" && url_is_loopback(&url)) {
        Some(raw.to_owned())
    } else {
        None
    }
}

/// Portal base for billing reads: the operator's `MERCURY_PORTAL_BASE_URL`
/// override (staging/dev, mirroring upstream's env escape hatch) or the
/// production Portal origin the desktop billing screen has always used.
/// An http off-loopback or userinfo-bearing override is ignored (prod).
pub fn portal_base_url() -> String {
    let raw = std::env::var("MERCURY_PORTAL_BASE_URL").unwrap_or_default();
    valid_portal_base(&raw).unwrap_or_else(|| PORTAL.into())
}

/// Whether `base` is exactly the production Portal origin (the sign-in pin
/// in `begin_login`), so a refresh minted by `renew_token` — which always
/// posts to `PORTAL` — belongs to this base.
fn is_portal_origin(base: &str) -> bool {
    reqwest::Url::parse(base.trim().trim_end_matches('/'))
        .is_ok_and(|url| url.origin().ascii_serialization() == PORTAL)
}

fn is_loopback_base(base: &str) -> bool {
    reqwest::Url::parse(base.trim().trim_end_matches('/'))
        .is_ok_and(|url| url_is_loopback(&url))
}

/// Whether a production Portal access token may be sent to `base` at all:
/// only the production Portal origin itself, or a loopback base (the local
/// dev/stub exemption — the same loopback allowance `valid_portal_base`
/// grants http). A foreign/staging base must never receive a prod-minted
/// token, usable or CLI-borrowed, so billing to one fails closed instead.
fn prod_token_send_allowed(base: &str) -> bool {
    is_portal_origin(base) || is_loopback_base(base)
}

/// Whether the billing read may run the refresh-token exchange for `base`.
/// Stricter than `prod_token_send_allowed`: `renew_token` always posts to
/// the production `PORTAL`, so only a production-origin base may refresh.
/// On a loopback stub an expired token is `Failed` locally and must never
/// trigger a real prod refresh (which a stub-side test could not detect,
/// since both paths end in `Failed` with no billing request sent).
fn refresh_allowed(base: &str) -> bool {
    is_portal_origin(base)
}

/// Outcome of one structured Portal billing read. Fail-open by construction:
/// only a genuine absence of an account (or HTTP 401) is `LoggedOut`; a
/// corrupt/unreadable or expired own session, a failed refresh, HTTP 403,
/// and other transport/HTTP/shape failures are `Failed` — callers map both
/// to a valid empty view instead of erroring. `Ready` carries the raw Portal
/// payload object plus the absolutized deep link (`portalUrl` from the
/// server when it pins to `base`/`PORTAL`, else the caller's fallback).
pub enum PortalStateFetch {
    Ready { payload: Value, portal_url: Option<String> },
    LoggedOut,
    Failed(String),
}

/// The Nous free tier (a claimed guest with no Portal account) for `dir`:
/// answered locally, never from a Portal round-trip.
pub fn has_free_tier_account_at(dir: &Path) -> bool {
    crate::free_tier::FreeTier::at(dir, PORTAL).is_ok_and(|tier| tier.active())
}

pub fn has_free_tier_account() -> bool {
    Session::default_dir().is_ok_and(|dir| has_free_tier_account_at(&dir))
}

const FOREIGN_PORTAL_BASE: &str = "Could not use the Portal session with this Portal address";

#[derive(Debug, PartialEq)]
enum AccountToken {
    Token(String),
    LoggedOut,
    Failed(String),
}

/// Map the locked re-read in `credential_tokens` to a billing token. Only
/// called when an own session existed at the first read: a non-owned result
/// means that session vanished under the lock (a concurrent disconnect), so
/// the borrowed CLI/guest token must not be sent as this account's — that
/// is `LoggedOut`, not a usable token. A refresh/transport failure is
/// `Failed`.
fn renewed_account_token(result: Result<(Tokens, bool)>) -> AccountToken {
    match result {
        Ok((token, true)) => AccountToken::Token(token.access_token),
        Ok((_, false)) => AccountToken::LoggedOut,
        Err(_) => AccountToken::Failed("Could not refresh the Portal session".into()),
    }
}

/// A billing-capable Portal access token for `dir`'s own session, or the
/// Python CLI's still-valid token when this installation has none. Unlike
/// inference credentials this never falls through to the free-tier guest:
/// a guest token has no billing account to read. Only a genuine absence of
/// an own (and CLI) session is `LoggedOut`; a present-but-unreadable or
/// expired own session, and a failed refresh, are `Failed`, so a broken
/// sign-in is not silently conflated with being signed out. Every token
/// returned here is prod-minted (own or CLI-borrowed), so it is gated by
/// destination: unless `prod_token_send_allowed(base)` (prod origin or
/// loopback), a present token is `Failed` and is never sent; a genuine
/// absence stays `LoggedOut`, since there is no token to leak. Refresh is
/// skipped when `base` is not the production Portal origin: `renew_token`
/// always posts the (long-lived) refresh token to `PORTAL` and mints a prod
/// token, neither of which belongs to a foreign/staging base — billing is a
/// fail-open read, so an expired token there is `Failed` instead. The
/// default configuration (`base == PORTAL`) refreshes exactly as before.
async fn account_access_token(dir: &Path, base: &str) -> AccountToken {
    let path = dir.join("portal-oauth.json");
    match read_own(&path) {
        Ok(Some(previous)) => {
            if previous.usable() {
                if !prod_token_send_allowed(base) {
                    return AccountToken::Failed(FOREIGN_PORTAL_BASE.into());
                }
                return AccountToken::Token(previous.access_token);
            }
            if previous.refresh_token.as_deref().is_some_and(|token| !token.is_empty()) {
                if !refresh_allowed(base) {
                    return AccountToken::Failed("The Portal session has expired. Sign in again".into());
                }
                return renewed_account_token(credential_tokens(&path).await);
            }
            AccountToken::Failed("The Portal session has expired. Sign in again".into())
        }
        Ok(None) => match cli_session_at(dir.to_owned()) {
            Some(token) if prod_token_send_allowed(base) => AccountToken::Token(token.access_token),
            Some(_) => AccountToken::Failed(FOREIGN_PORTAL_BASE.into()),
            None => AccountToken::LoggedOut,
        },
        Err(_) => AccountToken::Failed("Could not read the Portal session".into()),
    }
}

/// Pin a server-supplied portal deep link like `begin_login` pins the
/// verification origin: https only (http only from a loopback base to a
/// loopback host), no userinfo, the host must be the configured base's
/// host or the production Portal host, and the candidate's effective port
/// must equal the base's effective port (production Portal candidates must
/// additionally use the default https port). Anything else is rejected.
fn validated_portal_url(base: &str, candidate: &reqwest::Url) -> Option<String> {
    if !candidate.username().is_empty() || candidate.password().is_some() {
        return None;
    }
    let base_url = reqwest::Url::parse(base.trim().trim_end_matches('/')).ok();
    let scheme_ok = candidate.scheme() == "https"
        || (candidate.scheme() == "http"
            && base_url.as_ref().is_some_and(url_is_loopback)
            && url_is_loopback(candidate));
    if !scheme_ok {
        return None;
    }
    let host = candidate.host_str()?;
    let is_portal_host = host.eq_ignore_ascii_case(PORTAL_HOST);
    let is_base_host = base_url
        .as_ref()
        .and_then(reqwest::Url::host_str)
        .is_some_and(|base_host| base_host.eq_ignore_ascii_case(host));
    if !is_portal_host && !is_base_host {
        return None;
    }
    // Compare effective ports (explicit or scheme default): the candidate
    // must land on the base's port — for a loopback base that means the
    // stub's own port, not just any loopback port — and a production Portal
    // host must additionally use the default https port, never an alternate
    // such as :8443.
    let candidate_port = candidate.port_or_known_default();
    let base_port = base_url.as_ref().and_then(reqwest::Url::port_or_known_default);
    let port_ok = candidate_port.is_some()
        && candidate_port == base_port
        && (!is_portal_host || (candidate.scheme() == "https" && candidate_port == Some(443)));
    port_ok.then(|| candidate.to_string())
}

fn absolutize_portal_url(base: &str, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() { return None; }
    if let Ok(url) = reqwest::Url::parse(raw) {
        return validated_portal_url(base, &url);
    }
    let joined = reqwest::Url::parse(&format!("{}/", base.trim_end_matches('/')))
        .ok()?.join(raw).ok()?;
    validated_portal_url(base, &joined)
}

async fn portal_state(dir: &Path, base: &str, segment: &str, label: &str, fallback: &str) -> PortalStateFetch {
    let base = base.trim_end_matches('/');
    let token = match account_access_token(dir, base).await {
        AccountToken::Token(token) => token,
        AccountToken::LoggedOut => return PortalStateFetch::LoggedOut,
        AccountToken::Failed(message) => return PortalStateFetch::Failed(message),
    };
    // Defense in depth at the fetch site: no prod-minted token is sent to a
    // foreign base, whatever `account_access_token` returned.
    if !prod_token_send_allowed(base) {
        return PortalStateFetch::Failed(FOREIGN_PORTAL_BASE.into());
    }
    let response = match client() {
        Ok(client) => client.get(format!("{base}/api/billing/{segment}"))
            .bearer_auth(&token).header("Accept", "application/json").send().await,
        Err(_) => return PortalStateFetch::Failed("Could not reach Nous Portal".into()),
    };
    let mut response = match response {
        Ok(response) => response,
        Err(_) => return PortalStateFetch::Failed("Could not reach Nous Portal".into()),
    };
    if response.status().as_u16() == 401 { return PortalStateFetch::LoggedOut; }
    if !response.status().is_success() {
        return PortalStateFetch::Failed(format!("{label} is unavailable (HTTP {}).", response.status()));
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len() + chunk.len() > 256 * 1024 {
                    return PortalStateFetch::Failed(format!("{label} response exceeded the size limit."));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return PortalStateFetch::Failed("Could not reach Nous Portal".into()),
        }
    }
    let payload: Value = match serde_json::from_slice(&bytes) {
        Ok(value @ Value::Object(_)) => value,
        _ => return PortalStateFetch::Failed(format!("Invalid {} response", label.to_lowercase())),
    };
    let portal_url = payload["portalUrl"].as_str()
        .and_then(|raw| absolutize_portal_url(base, raw))
        .or_else(|| Some(fallback.replace("{base}", base)));
    PortalStateFetch::Ready { payload, portal_url }
}

/// Structured `GET {portal}/api/billing/state` for profile directory `dir`.
pub async fn billing_state_at(dir: &Path, base: &str) -> PortalStateFetch {
    portal_state(dir, base, "state", "Billing", "{base}/billing?topup=open").await
}

/// Structured `GET {portal}/api/billing/subscription` for profile directory `dir`.
pub async fn subscription_state_at(dir: &Path, base: &str) -> PortalStateFetch {
    portal_state(dir, base, "subscription", "Subscription", "{base}").await
}

pub async fn billing_state() -> PortalStateFetch {
    match Session::default_dir() {
        Ok(dir) => billing_state_at(&dir, &portal_base_url()).await,
        Err(_) => PortalStateFetch::Failed("could not load billing state".into()),
    }
}

pub async fn subscription_state() -> PortalStateFetch {
    match Session::default_dir() {
        Ok(dir) => subscription_state_at(&dir, &portal_base_url()).await,
        Err(_) => PortalStateFetch::Failed("could not load subscription state".into()),
    }
}

/// The stock desktop resolves billing on the Portal origin, independently of
/// the chosen inference provider. Only summarized display fields leave here.
pub async fn billing_overview() -> Result<Vec<(String,String)>> {
    let data = match billing_state().await {
        PortalStateFetch::Ready { payload, .. } => payload,
        PortalStateFetch::LoggedOut => bail!("Sign in with Nous Portal in Provider settings"),
        PortalStateFetch::Failed(message) => bail!("unexpected failure message"),
    };
    let mut rows=Vec::new();
    for (label,path) in [("Organization","/org/name"),("Role","/org/role"),("Credit balance (USD)","/balanceUsd"),
        ("Monthly spending cap (USD)","/monthlyCap/limitUsd"),("Auto-reload","/autoReload/enabled"),
        ("Reload threshold (USD)","/autoReload/thresholdUsd"),("Reload to (USD)","/autoReload/reloadToUsd"),
        ("Keep going on credits","/keepGoingOnCredits/enabled")]{
        let display=match data.pointer(path) {
            Some(Value::String(s)) if !s.trim().is_empty()=>s.chars().take(120).collect(),
            Some(Value::Number(n))=>n.to_string(),
            Some(Value::Bool(b))=>if *b{"On".into()}else{"Off".into()},
            _=>continue,
        }; rows.push((label.to_owned(),display));
    }
    if let Some(last)=data.pointer("/card/last4").and_then(Value::as_str).filter(|s|s.len()==4&&s.bytes().all(|b|b.is_ascii_digit())){
        let brand=data.pointer("/card/brand").and_then(Value::as_str).unwrap_or("Card").chars().take(30).collect::<String>();
        rows.push(("Payment method".into(),format!("{brand} •••• {last}")));
    }
    Ok(rows)
}

/// A hosted Hermes Cloud agent (the trimmed DTO of the portal's GET /api/agents).
#[derive(Clone, Debug, PartialEq)]
pub struct CloudAgent { pub id: String, pub name: String, pub status: String, pub dashboard_url: Option<String>, pub gateway_state: String }
/// An organization offered when a multi-org account must pick one (HTTP 409).
#[derive(Clone, Debug, PartialEq)]
pub struct CloudOrg { pub id: String, pub slug: Option<String>, pub name: String, pub role: String }
#[derive(Clone, Debug, PartialEq)]
pub enum CloudDiscovery { Agents { agents: Vec<CloudAgent>, org: Option<String> }, PickOrg(Vec<CloudOrg>) }

fn cloud_orgs(body: &Value) -> Vec<CloudOrg> {
    body["orgs"].as_array().into_iter().flatten().filter_map(|o| Some(CloudOrg { id: o["id"].as_str()?.into(), slug: o["slug"].as_str().map(str::to_owned),
        name: o["name"].as_str().or(o["id"].as_str())?.into(), role: o["role"].as_str().unwrap_or("MEMBER").into() })).collect()
}
fn cloud_agents_from(body: &Value) -> Vec<CloudAgent> {
    let list = body["agents"].as_array().or(body.as_array());
    list.into_iter().flatten().filter_map(|a| Some(CloudAgent { id: a["id"].as_str()?.into(), name: a["name"].as_str().or(a["id"].as_str())?.into(),
        status: a["status"].as_str().unwrap_or_default().into(),
        dashboard_url: a["dashboardUrl"].as_str().filter(|u| u.starts_with("https://")).map(str::to_owned),
        gateway_state: a["dashboardGatewayState"].as_str().unwrap_or("unknown").into() })).collect()
}

/// Discover the Hermes Cloud agents on the signed-in Nous account, scoped to `org` when given.
pub async fn cloud_agents(org: Option<&str>) -> Result<CloudDiscovery> {
    let token = credentials().await.context("Sign in to Hermes Cloud first")?;
    let mut url = reqwest::Url::parse(&format!("{PORTAL}/api/agents"))?;
    if let Some(org) = org { url.query_pairs_mut().append_pair("org", org); }
    let response = client()?.get(url).bearer_auth(&token.access_token).header("Accept", "application/json").send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    ensure!(bytes.len() <= 512 * 1024, "The agent list exceeded the size limit.");
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.as_u16() == 409 && body["error"] == "org_selection_required" { return Ok(CloudDiscovery::PickOrg(cloud_orgs(&body))); }
    if matches!(status.as_u16(), 401 | 403) { anyhow::bail!("Hermes Cloud did not accept this sign-in (HTTP {status}). Sign in again from Settings › Accounts."); }
    ensure!(status.is_success(), "Could not load your Hermes Cloud agents (HTTP {status}).");
    Ok(CloudDiscovery::Agents { agents: cloud_agents_from(&body), org: body.pointer("/org/slug").or(body.pointer("/org/id")).and_then(Value::as_str).map(str::to_owned) })
}

#[cfg(test)]
mod cloud_tests {
    use super::*;
    use serde_json::json;
    /// Network: list Portal models that can output images. `cargo test -- --ignored live_image_models`
    #[tokio::test] #[ignore = "needs a Nous Portal sign-in on this machine"]
    async fn live_image_models() {
        let token = credentials().await.unwrap();
        let body: Value = client().unwrap().get(format!("{}/models", token.inference_base_url)).bearer_auth(&token.access_token).send().await.unwrap().json().await.unwrap();
        let models = body["data"].as_array().unwrap();
        eprintln!("PORTAL models: {}", models.len());
        for m in models {
            let id = m["id"].as_str().unwrap_or_default();
            let out = m.pointer("/architecture/output_modalities").map(|v| v.to_string()).unwrap_or_default();
            if id.contains("image") || out.contains("image") { eprintln!("PORTAL image-capable: {id} out={out} in={}", m.pointer("/architecture/input_modalities").map(|v| v.to_string()).unwrap_or_default()); }
        }
    }
    /// Network, with this machine's real sign-in: `cargo test -- --ignored live_cloud`
    #[tokio::test] #[ignore = "needs a Nous Portal sign-in on this machine"]
    async fn live_cloud_discovery() {
        match cloud_agents(None).await {
            Ok(CloudDiscovery::Agents { agents, .. }) => {
                eprintln!("CLOUD: ok, {} agents", agents.len());
                for agent in agents.iter().filter_map(|a| a.dashboard_url.clone()).take(3) {
                    let flows = match client().unwrap().get(format!("{}/api/status", agent.trim_end_matches('/'))).send().await {
                        Ok(r) => { let status = r.status(); let v: Value = r.json().await.unwrap_or_default(); format!("{status} flows={}", v["auth_flows"]) }
                        Err(e) => format!("unreachable {e}"),
                    };
                    eprintln!("CLOUD agent: {flows}");
                }
            }
            Ok(CloudDiscovery::PickOrg(orgs)) => eprintln!("CLOUD: pick org ({})", orgs.len()),
            Err(e) => eprintln!("CLOUD: error {e:#}"),
        }
    }
    #[test]
    fn trims_agents_and_orgs() {
        let body = json!({"agents":[{"id":"a1","name":"Research","status":"running","dashboardUrl":"https://a1.agents.nousresearch.com","dashboardGatewayState":"active"},
            {"id":"a2","name":"New","status":"provisioning","dashboardUrl":null},{"id":"a3","dashboardUrl":"http://insecure"},{"name":"no id"}],"org":{"id":"o1","slug":"team"}});
        let agents = cloud_agents_from(&body);
        assert_eq!(agents.len(), 3);
        assert_eq!(agents[0].dashboard_url.as_deref(), Some("https://a1.agents.nousresearch.com"));
        assert_eq!(agents[1].dashboard_url, None, "provisioning");
        assert_eq!(agents[2].dashboard_url, None, "only https dashboards are offered");
        let orgs = cloud_orgs(&json!({"error":"org_selection_required","orgs":[{"id":"o1","slug":"team","name":"Team","role":"OWNER"},{"bad":1}]}));
        assert_eq!(orgs, vec![CloudOrg { id: "o1".into(), slug: Some("team".into()), name: "Team".into(), role: "OWNER".into() }]);
    }
}

#[cfg(test)]
mod billing_fetch_tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // The async tests here read the CLI session via `HERMES_HOME`, so each
    // takes the crate-wide serial lock (see `crate::test_serial`); the pure
    // predicate tests do not read the CLI session and stay parallel.
    use crate::test_serial::MERCURY_HOME_SERIAL;

    /// Raw loopback HTTP stub: answers every request with the same status/body
    /// and captures each request line for assertions.
    async fn stub_portal(status: u16, body: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let captured = captured.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let read = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]).into_owned();
                    captured.lock().unwrap().push(request);
                    let response = format!(
                        "HTTP/1.1 {status} Stub\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn write_session(dir: &Path) {
        let token = json!({
            "access_token": "fixture-access",
            "refresh_token": "fixture-refresh",
            "inference_base_url": INFERENCE,
            "expires_at": Utc::now().timestamp() + 3600,
            "scope": SCOPE,
        });
        // Plain JSON passes `secret::unseal` through, as in the fixture test above.
        std::fs::write(dir.join("portal-oauth.json"), token.to_string()).unwrap();
    }

    #[tokio::test]
    async fn billing_and_subscription_reads_return_structured_payloads() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path());
        let (base, seen) = stub_portal(200, r#"{"org":{"id":"o1","slug":"acme","name":"Acme","role":"OWNER"},"balanceUsd":"12.50","portalUrl":"/billing?topup=open"}"#).await;
        match billing_state_at(dir.path(), &base).await {
            PortalStateFetch::Ready { payload, portal_url } => {
                assert_eq!(payload["org"]["name"], "Acme");
                assert_eq!(payload["balanceUsd"], "12.50");
                assert_eq!(portal_url.as_deref(), Some(format!("{base}/billing?topup=open").as_str()));
            }
            _ => panic!("expected Ready billing payload"),
        }
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /api/billing/state "), "{}", requests[0]);
        assert!(requests[0].to_lowercase().contains("authorization: bearer fixture-access"), "{}", requests[0]);

        let (base, _) = stub_portal(200, r#"{"org":{"id":"o1"},"current":null,"tiers":[]}"#).await;
        match subscription_state_at(dir.path(), &base).await {
            PortalStateFetch::Ready { payload, portal_url } => {
                assert!(payload["current"].is_null());
                assert_eq!(portal_url.as_deref(), Some(base.as_str()));
            }
            _ => panic!("expected Ready subscription payload"),
        }
    }

    #[tokio::test]
    async fn billing_reads_fail_open_logged_out_and_failed() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        // Disconnected marker: the Python CLI session must not be borrowed, so
        // logged-out is deterministic even on a machine with a CLI sign-in.
        std::fs::write(dir.path().join("portal-disconnected"), b"disconnected").unwrap();
        assert!(matches!(billing_state_at(dir.path(), "http://127.0.0.1:1").await, PortalStateFetch::LoggedOut));
        assert!(matches!(subscription_state_at(dir.path(), "http://127.0.0.1:1").await, PortalStateFetch::LoggedOut));

        write_session(dir.path());
        let (base, _) = stub_portal(401, r#"{"error":"invalid_token"}"#).await;
        assert!(matches!(billing_state_at(dir.path(), &base).await, PortalStateFetch::LoggedOut));

        let (base, _) = stub_portal(500, r#"{"error":"boom"}"#).await;
        match billing_state_at(dir.path(), &base).await {
            PortalStateFetch::Failed(message) => assert!(message.contains("HTTP 500"), "unexpected failure message"),
            _ => panic!("expected Failed on HTTP 500"),
        }
        let (base, _) = stub_portal(200, "not json").await;
        assert!(matches!(
            subscription_state_at(dir.path(), &base).await,
            PortalStateFetch::Failed(_)
        ));
    }

    fn write_expired_session(dir: &Path, refresh_token: Option<&str>) {
        let mut token = json!({
            "access_token": "fixture-expired",
            "inference_base_url": INFERENCE,
            "expires_at": Utc::now().timestamp() - 3600,
            "scope": SCOPE,
        });
        if let Some(refresh) = refresh_token {
            token["refresh_token"] = json!(refresh);
        }
        std::fs::write(dir.join("portal-oauth.json"), token.to_string()).unwrap();
    }

    #[test]
    fn portal_url_is_pinned_to_base_or_portal_host() {
        let prod = "https://portal.nousresearch.com";
        assert_eq!(absolutize_portal_url(prod, "https://portal.nousresearch.com/billing?topup=open").as_deref(),
            Some("https://portal.nousresearch.com/billing?topup=open"));
        assert_eq!(absolutize_portal_url(prod, "/billing?topup=open").as_deref(),
            Some("https://portal.nousresearch.com/billing?topup=open"));
        // Foreign host, protocol-relative escape, downgrade, and userinfo
        // disguises are all rejected (caller then uses its own fallback).
        assert_eq!(absolutize_portal_url(prod, "https://evil.example/billing"), None);
        assert_eq!(absolutize_portal_url(prod, "//evil.example/billing"), None);
        assert_eq!(absolutize_portal_url(prod, "http://portal.nousresearch.com/billing"), None);
        assert_eq!(absolutize_portal_url(prod, "https://user@portal.nousresearch.com/billing"), None);
        assert_eq!(absolutize_portal_url(prod, "https://portal.nousresearch.com@evil.example/billing"), None);
        assert_eq!(absolutize_portal_url(prod, "javascript:alert(1)"), None);
        assert_eq!(absolutize_portal_url(prod, ""), None);
        // A staging base accepts its own host and the prod Portal host.
        let staging = "https://staging.example.com";
        assert_eq!(absolutize_portal_url(staging, "https://staging.example.com/billing").as_deref(),
            Some("https://staging.example.com/billing"));
        assert_eq!(absolutize_portal_url(staging, "https://portal.nousresearch.com/billing").as_deref(),
            Some("https://portal.nousresearch.com/billing"));
        assert_eq!(absolutize_portal_url(staging, "/billing").as_deref(),
            Some("https://staging.example.com/billing"));
        // http is allowed only from a loopback base to a loopback host.
        let loopback = "http://127.0.0.1:1234";
        assert_eq!(absolutize_portal_url(loopback, "http://127.0.0.1:1234/billing").as_deref(),
            Some("http://127.0.0.1:1234/billing"));
        assert_eq!(absolutize_portal_url(loopback, "http://evil.example/billing"), None);
        assert_eq!(absolutize_portal_url(prod, "http://127.0.0.1:1234/billing"), None);
        // A non-http(s) scheme to a loopback host is never scheme-ok,
        // even from a loopback base: http is the only downgrade, and
        // only onto loopback from loopback.
        assert_eq!(absolutize_portal_url(loopback, "ftp://127.0.0.1:1234/billing"), None);
        assert_eq!(absolutize_portal_url(loopback, "ws://127.0.0.1:1234/billing"), None);
        // Ports are pinned too: the candidate's effective port must equal the
        // base's, and the prod Portal host requires the default https port.
        assert_eq!(absolutize_portal_url(prod, "https://portal.nousresearch.com:8443/billing"), None);
        assert_eq!(absolutize_portal_url(prod, "https://portal.nousresearch.com:443/billing").as_deref(),
            Some("https://portal.nousresearch.com/billing"));
        assert_eq!(absolutize_portal_url(staging, "https://staging.example.com:8443/billing"), None);
        assert_eq!(absolutize_portal_url(loopback, "http://127.0.0.1:9999/billing"), None);
        assert_eq!(absolutize_portal_url(loopback, "http://127.0.0.1/billing"), None);
        // A non-default-port staging base keeps only its own port: prod-host
        // candidates on the default port no longer match the base port.
        let staging8443 = "https://staging.example.com:8443";
        assert_eq!(absolutize_portal_url(staging8443, "https://staging.example.com:8443/billing").as_deref(),
            Some("https://staging.example.com:8443/billing"));
        assert_eq!(absolutize_portal_url(staging8443, "https://portal.nousresearch.com/billing"), None);
    }

    #[test]
    fn portal_base_override_requires_https_off_loopback_and_no_userinfo() {
        assert_eq!(valid_portal_base("https://portal.nousresearch.com").as_deref(), Some("https://portal.nousresearch.com"));
        assert_eq!(valid_portal_base("https://staging.example.com/").as_deref(), Some("https://staging.example.com"));
        assert_eq!(valid_portal_base("http://127.0.0.1:8080").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(valid_portal_base("http://localhost:8080").as_deref(), Some("http://localhost:8080"));
        assert_eq!(valid_portal_base("http://staging.example.com"), None);
        assert_eq!(valid_portal_base("https://user@staging.example.com"), None);
        assert_eq!(valid_portal_base("https://user:pass@staging.example.com"), None);
        assert_eq!(valid_portal_base("ftp://staging.example.com"), None);
        assert_eq!(valid_portal_base(""), None);
        assert!(is_portal_origin("https://portal.nousresearch.com/"));
        assert!(!is_portal_origin("https://staging.example.com"));
        assert!(!is_portal_origin("http://127.0.0.1:1234"));
    }

    #[test]
    fn renewed_borrowed_token_after_own_session_vanishes_is_logged_out() {
        let make = || decode(&json!({"access_token":"borrowed","expires_in":3600,
            "scope":SCOPE,"inference_base_url":INFERENCE}), None).unwrap();
        assert_eq!(renewed_account_token(Ok((make(), true))), AccountToken::Token("borrowed".into()));
        // Concurrent disconnect: the locked re-read fell back to a borrowed
        // CLI/guest token; it must not be sent as this account's token.
        assert_eq!(renewed_account_token(Ok((make(), false))), AccountToken::LoggedOut);
        assert!(matches!(renewed_account_token(Err(anyhow::anyhow!("transport"))), AccountToken::Failed(_)));
    }

    #[test]
    fn origin_gate_allows_send_only_to_prod_or_loopback_and_refresh_only_to_prod() {
        // Send gate: prod origin and loopback (dev/stub exemption) only.
        assert!(prod_token_send_allowed("https://portal.nousresearch.com"));
        assert!(prod_token_send_allowed("https://portal.nousresearch.com:443/"));
        assert!(prod_token_send_allowed("http://127.0.0.1:1234"));
        assert!(prod_token_send_allowed("http://localhost:1234"));
        assert!(prod_token_send_allowed("https://[::1]:1234"));
        assert!(!prod_token_send_allowed("https://staging.example.com"));
        assert!(!prod_token_send_allowed("https://portal.nousresearch.com:8443"));
        assert!(!prod_token_send_allowed("not a url"));
        // Refresh gate: prod origin only. Foreign and loopback bases alike
        // refuse here, without any network (renew_token posts to prod).
        assert!(refresh_allowed("https://portal.nousresearch.com"));
        assert!(!refresh_allowed("https://staging.example.com"));
        assert!(!refresh_allowed("http://127.0.0.1:1234"));
        assert!(!refresh_allowed("https://portal.nousresearch.com:8443"));
    }

    #[tokio::test]
    async fn foreign_base_gates_own_tokens_without_network() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        // Direct predicate check first: foreign base + expired token must
        // refuse the refresh path here, where a regression fails without any
        // network call. The stub zero-request test alone cannot detect that
        // regression, because renew_token posts to prod and both the gated
        // and ungated paths end in Failed with no billing request sent.
        assert!(!refresh_allowed("https://staging.example.com"));
        assert!(!prod_token_send_allowed("https://staging.example.com"));

        // Still-usable own token: gated on a foreign base, usable on prod
        // and loopback bases. This path does no network either way, so the
        // Failed-vs-Token distinction detects a missing gate directly.
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path());
        assert!(matches!(
            account_access_token(dir.path(), "https://staging.example.com").await,
            AccountToken::Failed(_)
        ));
        assert_eq!(
            account_access_token(dir.path(), "https://portal.nousresearch.com").await,
            AccountToken::Token("fixture-access".into())
        );
        assert_eq!(
            account_access_token(dir.path(), "http://127.0.0.1:1234").await,
            AccountToken::Token("fixture-access".into())
        );

        // Expired own token with a refresh token on a foreign base: Failed,
        // refused by the refresh gate before any exchange could run.
        let dir = tempfile::tempdir().unwrap();
        write_expired_session(dir.path(), Some("fixture-refresh"));
        assert!(matches!(
            account_access_token(dir.path(), "https://staging.example.com").await,
            AccountToken::Failed(_)
        ));
    }

    #[tokio::test]
    async fn foreign_base_gates_cli_borrowed_token_without_network() {
        // Hold MERCURY_HOME_SERIAL for the whole test, declared before the
        // env guard so the guard drops (restoring HERMES_HOME) before the
        // lock releases (lock ordering: serial before env guard).
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        // cli_session_at resolves the CLI home from HERMES_HOME; point it at
        // a fixture auth.json for this test and restore the old value after.
        struct MercuryHomeGuard(Option<std::ffi::OsString>);
        impl Drop for MercuryHomeGuard {
            fn drop(&mut self) {
                // SAFETY: restores the value observed before this test set it.
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("HERMES_HOME", value),
                        None => std::env::remove_var("HERMES_HOME"),
                    }
                }
            }
        }
        let mercury_home = tempfile::tempdir().unwrap();
        let expires = chrono::DateTime::from_timestamp(Utc::now().timestamp() + 3600, 0)
            .unwrap()
            .to_rfc3339();
        let auth = json!({"providers": {"nous": {
            "portal_base_url": PORTAL,
            "access_token": "cli-access",
            "inference_base_url": INFERENCE,
            "expires_at": expires,
            "scope": SCOPE,
        }}});
        std::fs::write(mercury_home.path().join("auth.json"), auth.to_string()).unwrap();
        let _guard = MercuryHomeGuard(std::env::var_os("HERMES_HOME"));
        // SAFETY: MERCURY_HOME_SERIAL above serializes every test that reads
        // or mutates HERMES_HOME (see crate::test_serial), so no parallel
        // test reads it while pointed at the fixture; the guard restores
        // the previous value on drop, panic included.
        unsafe { std::env::set_var("HERMES_HOME", mercury_home.path()) };

        // No own session in this profile dir: the CLI token is borrowed, and
        // reading it is local-file only, so Failed-vs-Token detects the gate.
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            account_access_token(dir.path(), "https://staging.example.com").await,
            AccountToken::Failed(_)
        ));
        assert_eq!(
            account_access_token(dir.path(), "https://portal.nousresearch.com").await,
            AccountToken::Token("cli-access".into())
        );
        assert_eq!(
            account_access_token(dir.path(), "http://127.0.0.1:1234").await,
            AccountToken::Token("cli-access".into())
        );
    }

    #[tokio::test]
    async fn corrupt_session_is_failed_not_logged_out_and_403_is_failed() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("portal-oauth.json"), "not json {{{").unwrap();
        assert!(matches!(
            billing_state_at(dir.path(), "http://127.0.0.1:1").await,
            PortalStateFetch::Failed(_)
        ));
        write_session(dir.path());
        let (base, _) = stub_portal(403, r#"{"error":"forbidden"}"#).await;
        match billing_state_at(dir.path(), &base).await {
            PortalStateFetch::Failed(message) => assert!(message.contains("HTTP 403"), "unexpected failure message"),
            _ => panic!("expected Failed on HTTP 403"),
        }
    }

    #[tokio::test]
    async fn expired_session_on_foreign_base_skips_refresh() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        // Refresh is pinned to prod, so on a non-prod base an expired token
        // is Failed without sending the refresh token anywhere or hitting
        // the billing endpoint at all.
        let dir = tempfile::tempdir().unwrap();
        write_expired_session(dir.path(), Some("fixture-refresh"));
        let (base, seen) = stub_portal(200, r#"{"org":{"id":"o1"},"balanceUsd":"1"}"#).await;
        assert!(matches!(billing_state_at(dir.path(), &base).await, PortalStateFetch::Failed(_)));
        assert!(seen.lock().unwrap().is_empty(), "foreign base must receive no request");

        let dir = tempfile::tempdir().unwrap();
        write_expired_session(dir.path(), None);
        assert!(matches!(billing_state_at(dir.path(), &base).await, PortalStateFetch::Failed(_)));
    }

    #[tokio::test]
    async fn foreign_portal_url_from_server_falls_back_to_base() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path());
        let (base, _) = stub_portal(200, r#"{"org":{"id":"o1"},"balanceUsd":"1","portalUrl":"https://evil.example/phish"}"#).await;
        match billing_state_at(dir.path(), &base).await {
            PortalStateFetch::Ready { portal_url, .. } => {
                assert_eq!(portal_url.as_deref(), Some(format!("{base}/billing?topup=open").as_str()));
            }
            _ => panic!("expected Ready billing payload"),
        }
    }

    #[test]
    fn free_tier_account_lookup_requires_a_claimed_guest_in_the_default_dir() {
        const CHILD: &str = "MERCURY_TEST_FREE_TIER_LOOKUP_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(dir);
            assert!(!has_free_tier_account(), "no guest session means no free tier account");
            assert!(!has_free_tier_account_at(&dir));
            std::fs::write(dir.join("portal-guest.json"), r#"{"token":"anon-fixture","welcome_claim":true}"#).unwrap();
            assert!(has_free_tier_account(), "a claimed guest is a free tier account");
            assert!(has_free_tier_account_at(&dir));
            std::fs::write(dir.join("portal-guest.json"), r#"{"token":"anon-fixture","welcome_claim":false}"#).unwrap();
            assert!(!has_free_tier_account());
            assert!(!has_free_tier_account_at(&dir));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "portal::billing_fetch_tests::free_tier_account_lookup_requires_a_claimed_guest_in_the_default_dir"])
            .env(CHILD, dir.path())
            .env("MERCURY_DATA_DIR", dir.path())
            .env("HERMES_HOME", dir.path())
            .output().unwrap();
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{}", String::from_utf8_lossy(&result.stdout));
    }

    #[tokio::test]
    async fn billing_payload_at_the_size_limit_is_accepted_and_past_it_rejected() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path());
        // Exactly at the 256 KiB cap is inside it; one byte past is not.
        let body = |extra: usize| -> &'static str {
            let padding = "x".repeat(256 * 1024 - 8 + extra);
            Box::leak(format!(r#"{{"a":"{padding}"}}"#).into_boxed_str())
        };
        let (base, _) = stub_portal(200, body(0)).await;
        match billing_state_at(dir.path(), &base).await {
            PortalStateFetch::Ready { payload, .. } => {
                assert_eq!(payload["a"].as_str().unwrap().len(), 256 * 1024 - 8);
            }
            PortalStateFetch::Failed(_message) => {
                panic!("a payload exactly at the size limit must load")
            }
            _ => panic!("expected Ready billing payload"),
        }
        let (base, _) = stub_portal(200, body(1)).await;
        match billing_state_at(dir.path(), &base).await {
            PortalStateFetch::Failed(message) => {
                assert!(message.contains("exceeded the size limit"))
            }
            _ => panic!("expected Failed past the size limit"),
        }
    }

    /// Restores the env vars a test overwrites, on drop (panic included).
    struct PortalEnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl PortalEnvGuard {
        fn capture(names: [&'static str; 3]) -> Self {
            Self(names.iter().map(|name| (*name, std::env::var_os(name))).collect())
        }
    }
    impl Drop for PortalEnvGuard {
        fn drop(&mut self) {
            // SAFETY: MERCURY_HOME_SERIAL serializes every test that
            // mutates these variables; the guard restores the values
            // observed before the test set them.
            unsafe {
                for (name, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn portal_base_url_honors_only_valid_overrides() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        let _guard = PortalEnvGuard::capture(["MERCURY_PORTAL_BASE_URL", "MERCURY_DATA_DIR", "HERMES_HOME"]);
        let set = |value: Option<&str>| {
            // SAFETY: MERCURY_HOME_SERIAL above serializes every test
            // that reads or mutates MERCURY_PORTAL_BASE_URL.
            unsafe {
                match value {
                    Some(value) => std::env::set_var("MERCURY_PORTAL_BASE_URL", value),
                    None => std::env::remove_var("MERCURY_PORTAL_BASE_URL"),
                }
            }
        };
        set(None);
        assert_eq!(portal_base_url(), PORTAL, "unset override is the production Portal");
        set(Some("https://staging.example.com/"));
        assert_eq!(portal_base_url(), "https://staging.example.com", "a valid https override wins, sans trailing slash");
        set(Some("http://127.0.0.1:9999"));
        assert_eq!(portal_base_url(), "http://127.0.0.1:9999", "a loopback http override wins");
        set(Some("http://staging.example.com"));
        assert_eq!(portal_base_url(), PORTAL, "an http off-loopback override is ignored");
        set(Some("https://user:pass@staging.example.com"));
        assert_eq!(portal_base_url(), PORTAL, "a userinfo-bearing override is ignored");
        set(Some("not a url"));
        assert_eq!(portal_base_url(), PORTAL, "an unparsable override is ignored");
    }

    #[tokio::test]
    async fn billing_overview_summarizes_the_billing_payload() {
        let _serial = MERCURY_HOME_SERIAL.lock().await;
        let _guard = PortalEnvGuard::capture(["MERCURY_PORTAL_BASE_URL", "MERCURY_DATA_DIR", "HERMES_HOME"]);
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path());
        let (base, seen) = stub_portal(200, r#"{"org":{"name":"Acme Corp","role":"OWNER"},"balanceUsd":12.5,"monthlyCap":{"limitUsd":100},"autoReload":{"enabled":true,"thresholdUsd":5,"reloadToUsd":20},"keepGoingOnCredits":{"enabled":false},"card":{"brand":"Visa","last4":"4242"}}"#).await;
        // SAFETY: MERCURY_HOME_SERIAL above serializes every test that
        // reads or mutates these variables (see the guard).
        unsafe {
            std::env::set_var("MERCURY_DATA_DIR", dir.path());
            std::env::set_var("HERMES_HOME", dir.path());
            std::env::set_var("MERCURY_PORTAL_BASE_URL", &base);
        }
        let rows = billing_overview().await.unwrap();
        assert_eq!(rows, vec![
            ("Organization".into(), "Acme Corp".into()),
            ("Role".into(), "OWNER".into()),
            ("Credit balance (USD)".into(), "12.5".into()),
            ("Monthly spending cap (USD)".into(), "100".into()),
            ("Auto-reload".into(), "On".into()),
            ("Reload threshold (USD)".into(), "5".into()),
            ("Reload to (USD)".into(), "20".into()),
            ("Keep going on credits".into(), "Off".into()),
            ("Payment method".into(), "Visa •••• 4242".into()),
        ]);
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /api/billing/state "), "{}", requests[0]);
    }
}
