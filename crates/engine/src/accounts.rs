//! Settings › Providers › Accounts: the subscription sign-ins beyond Nous
//! Portal, ported from hermes_cli/web_server_oauth.py `_OAUTH_PROVIDER_CATALOG`
//! and the device-code flows in hermes_cli/auth_{codex,xai,minimax}.py.
//! Device-code providers sign in inside the app. The Claude CLI signs in under
//! the selected profile. Other external CLIs keep their terminal flow.
//! Tokens are stored in the desktop's own `accounts-oauth.json` (0600) and
//! refreshed before each turn; a chat whose base URL is an account's inference
//! URL with no API key is authenticated with that account.
use crate::{CancellationToken, Config, Session};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use reqwest::Client;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};
use tokio::time::{Instant, sleep};

mod sign_in;

pub use sign_in::{Event, Outcome, SignIn, Start, Step, cli_connected, cli_disconnect};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow { DeviceCode, External }

/// A CLI-backed provider's own sign-in, when Mercury can run it and judge its outcome.
#[derive(Clone, Copy, Debug)]
pub struct Login {
    /// The CLI that runs the sign-in.
    pub program: &'static str,
    /// Its sign-in argv tail.
    pub args: &'static [&'static str],
    pub dir_env: &'static str,
    pub status: &'static [&'static str],
    pub logout: &'static [&'static str],
}

#[derive(Clone, Debug)]
pub struct Provider {
    pub id: &'static str, pub name: &'static str, pub flow: Flow, pub cli_command: &'static str, pub docs_url: &'static str,
    /// Where chats run once signed in, and a sensible first model.
    pub base_url: &'static str, pub default_model: &'static str, pub description: &'static str,
    /// The sign-in Mercury can run for this provider; `None` keeps its terminal/device-code flow.
    pub login: Option<Login>,
}

const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_ISSUER: &str = "https://auth.openai.com";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const XAI_ISSUER: &str = "https://auth.x.ai";
const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const MINIMAX_CLIENT_ID: &str = "78257093-7e40-4613-99e0-527b14b39113";
const MINIMAX_SCOPE: &str = "group_id profile model.completion";
const MINIMAX_PORTAL: &str = "https://api.minimax.io";
const QWEN_CLIENT_ID: &str = "f0304373b74a44d2b584a3fb70ca9e56";
const QWEN_TOKEN_URL: &str = "https://chat.qwen.ai/api/v1/oauth2/token";

/// The Electron Accounts list, after Nous Portal (which has its own featured card).
pub const CATALOG: &[Provider] = &[
    Provider { id: "openai-codex", name: "ChatGPT or Codex Subscription", flow: Flow::DeviceCode, cli_command: "hermes auth add openai-codex",
        docs_url: "https://platform.openai.com/docs", base_url: "https://chatgpt.com/backend-api/codex", default_model: "gpt-5.5",
        description: "Use your ChatGPT Plus, Pro or Business plan", login: None },
    Provider { id: "qwen-oauth", name: "Qwen (via Qwen CLI)", flow: Flow::External, cli_command: "qwen",
        docs_url: "https://github.com/QwenLM/qwen-code", base_url: "https://portal.qwen.ai/v1", default_model: "qwen3-coder-plus",
        description: "Signs in through the Qwen CLI, then Mercury reuses it", login: None },
    Provider { id: "minimax-oauth", name: "MiniMax (OAuth)", flow: Flow::DeviceCode, cli_command: "hermes auth add minimax-oauth",
        docs_url: "https://www.minimax.io", base_url: "https://api.minimax.io/anthropic", default_model: "MiniMax-M2",
        description: "MiniMax coding plan", login: None },
    Provider { id: "xai-oauth", name: "xAI Grok OAuth (SuperGrok / Premium+)", flow: Flow::DeviceCode, cli_command: "hermes auth add xai-oauth",
        docs_url: "https://hermes-agent.nousresearch.com/docs/guides/xai-grok-oauth", base_url: "https://api.x.ai/v1", default_model: "grok-4",
        description: "Use your SuperGrok or X Premium+ subscription", login: None },
    Provider { id: "anthropic", name: "Anthropic Account", flow: Flow::External, cli_command: "hermes auth add anthropic",
        docs_url: "https://docs.claude.com/en/api/getting-started", base_url: "https://api.anthropic.com/v1", default_model: "claude-sonnet-4-5",
        description: "Sign in from the terminal, or use an API key", login: None },
    Provider { id: "claude-code", name: "Anthropic OAuth: Required Extra Usage Credits to Use Subscription", flow: Flow::External, cli_command: "claude auth login",
        docs_url: "https://docs.claude.com/en/docs/claude-code", base_url: "https://api.anthropic.com/v1", default_model: "claude-sonnet-4-5",
        description: "Sign in to Claude Code for this profile",
        login: Some(Login {
            program: "claude", args: &["auth", "login"], dir_env: "CLAUDE_CONFIG_DIR",
            status: &["auth", "status"], logout: &["auth", "logout"],
        }) },
];
pub fn provider(id: &str) -> Option<&'static Provider> { CATALOG.iter().find(|p| p.id == id) }
/// The account whose inference URL a chat's base URL names.
pub fn for_base_url(base: &str) -> Option<&'static Provider> {
    let base = base.trim().trim_end_matches('/');
    CATALOG.iter().find(|p| p.flow == Flow::DeviceCode && p.base_url == base).or_else(|| (base == "https://portal.qwen.ai/v1").then(|| provider("qwen-oauth")).flatten())
}

/// MiniMax moved its OAuth endpoints to account.minimax.io behind 307s; follow
/// those (method and body kept) only within https *.minimax.io.
fn follow_redirect(id: &str, url: &reqwest::Url, previous: usize) -> bool {
    id == "minimax-oauth" && previous < 3 && url.scheme() == "https"
        && url.host_str().is_some_and(|h| h == "minimax.io" || h.ends_with(".minimax.io"))
}
fn client(id: &str) -> Result<Client> {
    let id = id.to_owned();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if follow_redirect(&id, attempt.url(), attempt.previous().len()) { attempt.follow() } else { attempt.stop() }
    });
    Ok(Client::builder().user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(20)).redirect(policy).no_proxy().build()?)
}
fn now() -> i64 { chrono::Utc::now().timestamp() }

fn minimax_url(endpoint: &str) -> String {
    let portal = MINIMAX_PORTAL;
    #[cfg(test)]
    let portal = tests::MINIMAX_FIXTURE.try_with(Clone::clone).unwrap_or_else(|_| portal.to_owned());
    format!("{portal}/oauth/{endpoint}")
}

// ---------------------------------------------------------------- store
/// The desktop's account store and the upstream CLI home it may borrow a sign-in from.
struct Store { path: PathBuf, cli_home: Option<PathBuf> }
impl Store {
    fn live() -> Result<Self> { Ok(Self { path: Session::default_dir()?.join("accounts-oauth.json"), cli_home: upstream_home() }) }
    /// An unreadable store is an error, never an empty one: treating it as empty would let a chat
    /// fall back to another sign-in, and the next save would replace every other account.
    fn read(&self) -> Result<BTreeMap<String, Value>> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&crate::secret::unseal(text.trim())?).context("Your saved accounts could not be read"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error).context("Your saved accounts could not be read"),
        }
    }
    fn write(&self, store: &BTreeMap<String, Value>) -> Result<()> {
        let dir = self.path.parent().context("No store directory")?;
        std::fs::create_dir_all(dir)?;
        let temp = tempfile::NamedTempFile::new_in(dir)?;
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o600))?; }
        std::io::Write::write_all(&mut temp.as_file(), crate::secret::seal(dir, &serde_json::to_string(store)?)?.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        Ok(())
    }
    fn lock_file(&self, name: &str) -> Result<std::fs::File> {
        let dir = self.path.parent().context("No store directory")?;
        std::fs::create_dir_all(dir)?;
        Ok(std::fs::File::options().read(true).write(true).create(true).truncate(false).open(dir.join(name))?)
    }
    /// Held only while the store is read and rewritten, so a sign-out never waits on the network.
    fn edit<T>(&self, change: impl FnOnce(&mut BTreeMap<String, Value>) -> Result<T>) -> Result<T> {
        use fs2::FileExt;
        let lock = self.lock_file("accounts-oauth.lock")?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match lock.try_lock_exclusive() {
                Ok(()) => break,
                Err(e) if e.kind() == fs2::lock_contended_error().kind() && std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => return Err(e).context("Could not open your saved accounts"),
            }
        }
        let mut store = self.read()?;
        let result = change(&mut store)?;
        self.write(&store)?;
        Ok(result)
    }
    /// One refresh at a time across windows and the gateway: a rotating refresh token is spent once.
    async fn refreshing(&self) -> Result<std::fs::File> {
        use fs2::FileExt;
        let lock = self.lock_file("accounts-refresh.lock")?;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match lock.try_lock_exclusive() {
                Ok(()) => return Ok(lock),
                // Windows reports a held lock as its own error, not WouldBlock.
                Err(e) if e.kind() == fs2::lock_contended_error().kind() && Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
                Err(e) => return Err(e).context("Could not renew the account session"),
            }
        }
    }
    fn save(&self, id: &str, mut state: Value) -> Result<()> {
        state["grant"] = json!(crate::provider::new_grant_identity());
        self.edit(|store| { store.insert(id.into(), state); Ok(()) })
    }
    /// A provider the upstream CLI signed in to (~/.hermes/auth.json), read-only.
    fn cli_state(&self, id: &str) -> Option<Value> {
        let store: Value = serde_json::from_slice(&std::fs::read(self.cli_home.as_ref()?.join("auth.json")).ok()?).ok()?;
        let state = store.pointer(&format!("/providers/{id}"))?.clone();
        (state.get("access_token").and_then(Value::as_str).is_some_and(|t| !t.is_empty())
            || state.pointer("/tokens/access_token").and_then(Value::as_str).is_some_and(|t| !t.is_empty())).then_some(state)
    }
}
fn save(id: &str, state: Value) -> Result<()> { Store::live()?.save(id, state) }

/// The stock CLI's home, whose `auth.json` holds the sign-ins Mercury reads.
pub fn upstream_home() -> Option<PathBuf> {
    std::env::var_os("HERMES_HOME").map(PathBuf::from).or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join(".hermes")))
}
fn qwen_creds_path() -> Option<PathBuf> {
    #[cfg(test)]
    if let Ok(path) = tests::QWEN_FIXTURE.try_with(Clone::clone) { return Some(path); }
    directories::BaseDirs::new().map(|d| d.home_dir().join(".qwen/oauth_creds.json"))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status { pub logged_in: bool, pub source: String }
pub fn status(id: &str) -> Status {
    let Ok(store) = Store::live() else { return Status::default() };
    if store.read().ok().and_then(|s| s.get(id)?["access_token"].as_str().map(str::to_owned)).is_some_and(|t| !t.is_empty()) {
        return Status { logged_in: true, source: "Signed in here".into() };
    }
    match id {
        "qwen-oauth" => if qwen_creds_path().is_some_and(|p| p.is_file()) { return Status { logged_in: true, source: "Qwen CLI".into() } },
        "claude-code" => if directories::BaseDirs::new().is_some_and(|d| d.home_dir().join(".claude/.credentials.json").is_file()) { return Status { logged_in: true, source: "Claude Code".into() } },
        _ => {}
    }
    if store.cli_state(id).is_some() { return Status { logged_in: true, source: "upstream CLI".into() }; }
    Status::default()
}
pub fn disconnect(id: &str) -> Result<bool> { Store::live()?.edit(|store| Ok(store.remove(id).is_some())) }

// ---------------------------------------------------------------- device login
#[derive(Clone)]
pub struct DeviceLogin {
    pub provider: &'static str, pub verification_url: String, pub user_code: String,
    secret: Value, expires: Instant, interval: u64,
}
impl std::fmt::Debug for DeviceLogin { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("DeviceLogin([private])") } }

fn random_url_safe(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf).expect("system RNG");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}
fn s256(verifier: &str) -> String { base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes())) }
fn https_on(url: &str, host_suffix: &str) -> Result<String> {
    let parsed = reqwest::Url::parse(url).context("Invalid verification URL")?;
    ensure!(parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| h == host_suffix || h.ends_with(&format!(".{host_suffix}"))), "Unexpected sign-in page origin");
    Ok(parsed.to_string())
}

async fn xai_token_endpoint(client: &Client) -> Result<String> {
    let body: Value = client.get(format!("{XAI_ISSUER}/.well-known/openid-configuration")).send().await?.json().await?;
    let endpoint = body["token_endpoint"].as_str().context("xAI discovery returned no token endpoint")?;
    https_on(endpoint, "x.ai")
}

pub async fn begin(id: &str) -> Result<DeviceLogin> {
    let provider = provider(id).filter(|p| p.flow == Flow::DeviceCode).context("This provider signs in from its own CLI")?;
    let client = client(id)?;
    let (url, code, secret, ttl, interval) = match id {
        "openai-codex" => {
            let response = client.post(format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode")).json(&json!({"client_id":CODEX_CLIENT_ID})).send().await?;
            if response.status().as_u16() == 429 { bail!("OpenAI is rate-limiting sign-in requests. Wait a minute and try again."); }
            ensure!(response.status().is_success(), "OpenAI sign-in returned HTTP {}", response.status());
            let body: Value = response.json().await?;
            let code = body["user_code"].as_str().context("Missing user code")?.to_owned();
            let interval = body["interval"].as_u64().or_else(|| body["interval"].as_str()?.parse().ok()).unwrap_or(5).max(3);
            (format!("{CODEX_ISSUER}/codex/device"), code.clone(), json!({"device_auth_id":body["device_auth_id"],"user_code":code}), 15 * 60, interval)
        }
        "xai-oauth" => {
            let response = client.post(format!("{XAI_ISSUER}/oauth2/device/code")).header("Accept", "application/json").form(&[("client_id", XAI_CLIENT_ID), ("scope", XAI_SCOPE)]).send().await?;
            ensure!(response.status().is_success(), "xAI sign-in returned HTTP {}", response.status());
            let body: Value = response.json().await?;
            let url = https_on(body["verification_uri_complete"].as_str().or(body["verification_uri"].as_str()).context("Missing verification URL")?, "x.ai")?;
            (url, body["user_code"].as_str().context("Missing user code")?.into(), json!({"device_code":body["device_code"],"token_endpoint":xai_token_endpoint(&client).await?}),
                body["expires_in"].as_u64().unwrap_or(600), body["interval"].as_u64().unwrap_or(5).max(1))
        }
        "minimax-oauth" => {
            let (verifier, state) = (random_url_safe(32), random_url_safe(16));
            let response = client.post(minimax_url("code")).header("Accept", "application/json").header("x-request-id", uuid_v4())
                .form(&[("response_type", "code"), ("client_id", MINIMAX_CLIENT_ID), ("scope", MINIMAX_SCOPE), ("code_challenge", &s256(&verifier)), ("code_challenge_method", "S256"), ("state", &state)]).send().await?;
            ensure!(response.status().is_success(), "MiniMax sign-in returned HTTP {}", response.status());
            let body: Value = response.json().await?;
            ensure!(body["state"].as_str() == Some(state.as_str()), "MiniMax sign-in state mismatch");
            let url = https_on(body["verification_uri"].as_str().context("Missing verification URL")?, "minimax.io")?;
            let code: String = body["user_code"].as_str().context("Missing user code")?.into();
            let ttl = expiry_unix(body["expired_in"].as_i64().unwrap_or(600)).saturating_sub(now()).clamp(60, 3600) as u64;
            (url, code.clone(), json!({"user_code":code,"verifier":verifier}), ttl, body["interval"].as_u64().map(|ms| if ms > 100 { ms / 1000 } else { ms }).unwrap_or(2).max(1))
        }
        _ => bail!("Unknown provider"),
    };
    Ok(DeviceLogin { provider: provider.id, verification_url: url, user_code: code, secret, expires: Instant::now() + Duration::from_secs(ttl.min(3600)), interval })
}

fn uuid_v4() -> String { let r = random_url_safe(16); r }
/// MiniMax `expired_in`: unix ms, unix seconds, or a TTL.
fn expiry_unix(value: i64) -> i64 { if value > 1_000_000_000_000 { value / 1000 } else if value > 1_000_000_000 { value } else { now() + value } }

impl DeviceLogin {
    pub async fn finish(self, cancel: CancellationToken) -> Result<()> {
        tokio::select! {
            _ = cancel.cancelled() => bail!("Sign-in cancelled"),
            result = tokio::time::timeout_at(self.expires, self.poll()) => result.context("The sign-in code expired")?,
        }
    }
    async fn poll(&self) -> Result<()> {
        let client = client(self.provider)?;
        let mut interval = self.interval;
        loop {
            sleep(Duration::from_secs(interval)).await;
            match self.provider {
                "openai-codex" => {
                    let response = client.post(format!("{CODEX_ISSUER}/api/accounts/deviceauth/token")).json(&self.secret).send().await?;
                    if matches!(response.status().as_u16(), 403 | 404) { continue; }
                    ensure!(response.status().is_success(), "OpenAI sign-in returned HTTP {}", response.status());
                    let code: Value = response.json().await?;
                    let tokens: Value = client.post(CODEX_TOKEN_URL).form(&[("grant_type", "authorization_code"), ("code", code["authorization_code"].as_str().context("Missing authorization code")?),
                        ("redirect_uri", &format!("{CODEX_ISSUER}/deviceauth/callback")), ("client_id", CODEX_CLIENT_ID), ("code_verifier", code["code_verifier"].as_str().context("Missing code verifier")?)])
                        .send().await?.error_for_status().context("OpenAI token exchange failed")?.json().await?;
                    return save(self.provider, token_state(&tokens, None, json!({}))?);
                }
                "xai-oauth" => {
                    let endpoint = self.secret["token_endpoint"].as_str().context("Missing token endpoint")?;
                    let response = client.post(endpoint).header("Accept", "application/json").form(&[("grant_type", "urn:ietf:params:oauth:grant-type:device_code"), ("client_id", XAI_CLIENT_ID), ("device_code", self.secret["device_code"].as_str().unwrap_or_default())]).send().await?;
                    let status = response.status();
                    let body: Value = response.json().await.unwrap_or(Value::Null);
                    if status.is_success() { return save(self.provider, token_state(&body, None, json!({"token_endpoint":endpoint}))?); }
                    match body["error"].as_str() {
                        Some("authorization_pending") => {}
                        Some("slow_down") => interval = (interval + 5).min(60),
                        Some("access_denied") => bail!("xAI sign-in was declined"),
                        Some("expired_token") => bail!("The xAI sign-in code expired"),
                        _ => bail!("xAI sign-in returned HTTP {status}"),
                    }
                }
                "minimax-oauth" => {
                    let response = client.post(minimax_url("token")).header("Accept", "application/json").form(&[("grant_type", "urn:ietf:params:oauth:grant-type:user_code"), ("client_id", MINIMAX_CLIENT_ID),
                        ("user_code", self.secret["user_code"].as_str().unwrap_or_default()), ("code_verifier", self.secret["verifier"].as_str().unwrap_or_default())]).send().await?;
                    ensure!(response.status().is_success(), "MiniMax sign-in returned HTTP {}", response.status());
                    let body: Value = response.json().await.unwrap_or(Value::Null);
                    match body["status"].as_str() {
                        Some("success") => {
                            let expires = expiry_unix(body["expired_in"].as_i64().context("Missing expiry")?);
                            return save(self.provider, json!({"access_token":body["access_token"],"refresh_token":body["refresh_token"],"expires_at":expires}));
                        }
                        Some("error") => bail!("MiniMax reported an error. Try again later."),
                        _ => {}
                    }
                }
                _ => bail!("Unknown provider"),
            }
        }
    }
}

fn token_state(body: &Value, previous: Option<&Value>, extra: Value) -> Result<Value> {
    let access = body["access_token"].as_str().filter(|t| !t.is_empty()).context("The provider returned no access token")?;
    let refresh = body["refresh_token"].as_str().or(previous.and_then(|p| p["refresh_token"].as_str())).unwrap_or_default();
    let expires = body["expires_in"].as_i64().map(|s| now() + s).or_else(|| jwt_exp(access)).unwrap_or(now() + 3600);
    let mut state = json!({"access_token":access,"refresh_token":refresh,"expires_at":expires});
    if let (Some(map), Some(extra)) = (state.as_object_mut(), extra.as_object()) { map.extend(extra.clone()); }
    if let (Some(prev), Some(map)) = (previous.and_then(Value::as_object), state.as_object_mut()) {
        for (k, v) in prev { map.entry(k.clone()).or_insert(v.clone()); }
    }
    Ok(state)
}
fn jwt_exp(token: &str) -> Option<i64> {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?.trim_end_matches('=')).ok()?;
    serde_json::from_slice::<Value>(&payload).ok()?["exp"].as_i64()
}

// ---------------------------------------------------------------- runtime
fn name(id: &str) -> &str { provider(id).map_or(id, |p| p.name) }
/// The access token while it has more than two minutes left.
fn current(state: &Value) -> Option<String> {
    let expires = state["expires_at"].as_i64().or_else(|| state["access_token"].as_str().and_then(jwt_exp)).unwrap_or(i64::MAX);
    (expires > now() + 120).then(|| state["access_token"].as_str().map(str::to_owned)).flatten()
}

/// A fresh access token for `id`, refreshing (and saving) it when near expiry.
pub async fn access_token(id: &str) -> Result<String> {
    if id == "qwen-oauth" { return qwen_token().await; }
    token_from(&Store::live()?, id, |id, state| async move { refresh(&id, state).await }).await
}

async fn token_from<F, Fut>(store: &Store, id: &str, refresh: F) -> Result<String>
where
    F: FnOnce(String, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    Ok(credential_from(store, id, refresh).await?.0)
}

pub(crate) async fn request_credential(id: &'static str) -> Result<crate::provider::RequestCredential> {
    use crate::provider::RequestCredential;
    if id == "qwen-oauth" { return Ok(RequestCredential::borrowed(qwen_token().await?)); }
    let store = Store::live()?;
    let (key, version) = credential_from(&store, id, |id, state| async move { refresh(&id, state).await }).await?;
    Ok(match version {
        Some(version) => RequestCredential::managed(key, version.grant.clone(), move |failed| Box::pin(async move {
            recover_credential(&store, id, &version, &failed, |id, state| async move { refresh(&id, state).await }).await
        })),
        None => RequestCredential::borrowed(key),
    })
}

pub(crate) fn grant_for_token(id: &str, key: &str) -> Option<String> {
    let state = Store::live().ok()?.read().ok()?.remove(id)?;
    (state["access_token"].as_str() == Some(key)).then(|| grant(&state))
}

fn grant(state: &Value) -> String {
    crate::provider::grant_identity(
        state["grant"].as_str(),
        state["access_token"].as_str().unwrap_or_default(),
        state["refresh_token"].as_str(),
    )
}

// The sign-in owns the quota cooldown. A single renewal belongs to one
// version of that sign-in, even if the provider reissues the same bearer.
struct GrantVersion {
    grant: String,
    generation: [u8; 32],
}

impl GrantVersion {
    fn read(state: &Value) -> Self {
        Self {
            grant: grant(state),
            // Older writers can rotate just the refresh token or expiry.
            // Keep a fingerprint, never another copy of the refresh token.
            generation: crate::provider::digest(&[
                state["refresh_generation"].as_str().unwrap_or_default(),
                state["refresh_token"].as_str().unwrap_or_default(),
                &state["expires_at"].to_string(),
            ]),
        }
    }
}

async fn credential_from<F, Fut>(store: &Store, id: &str, refresh: F) -> Result<(String, Option<GrantVersion>)>
where
    F: FnOnce(String, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let Some(state) = store.read()?.get(id).cloned() else {
        // The upstream CLI owns a grant it signed in with: refreshing it here would spend the CLI's
        // rotating refresh token and leave the CLI signed out, so only a current token is borrowed.
        let cli = store.cli_state(id).with_context(|| format!("Sign in to {} in Settings › Accounts", name(id)))?;
        let cli = if cli.get("tokens").is_some() { cli["tokens"].clone() } else { cli };
        let key = current(&cli).with_context(|| format!("The upstream CLI sign-in for {} has expired. Run the upstream CLI once to renew it, or sign in here in Settings › Accounts", name(id)))?;
        return Ok((key, None));
    };
    if let Some(token) = current(&state) { return Ok((token, Some(GrantVersion::read(&state)))); }
    let _refreshing = store.refreshing().await?;
    // Another request may have renewed the session, or it was signed out, while this one waited.
    let state = store.read()?.get(id).cloned().with_context(|| format!("Sign in to {} in Settings › Accounts", name(id)))?;
    if let Some(token) = current(&state) { return Ok((token, Some(GrantVersion::read(&state)))); }
    let renewed = refresh(id.to_owned(), state.clone()).await?;
    let (token, version) = replace_token(store, id, &state, renewed)?;
    Ok((token, Some(version)))
}

async fn recover_credential<F, Fut>(store: &Store, id: &str, expected: &GrantVersion, failed: &str, refresh: F) -> Result<Option<String>>
where
    F: FnOnce(String, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let _refreshing = store.refreshing().await?;
    let Some(state) = store.read()?.remove(id) else { return Ok(None) };
    let latest = GrantVersion::read(&state);
    if latest.grant != expected.grant {
        return Ok(None);
    }
    if latest.generation != expected.generation || state["access_token"].as_str() != Some(failed) {
        return Ok(current(&state).filter(|token| token != failed));
    }
    if state["refresh_token"].as_str().is_none_or(str::is_empty) {
        return Ok(None);
    }
    let renewed = refresh(id.to_owned(), state.clone()).await?;
    let (token, _) = replace_token(store, id, &state, renewed)?;
    Ok((token != failed).then_some(token))
}

fn replace_token(store: &Store, id: &str, state: &Value, mut renewed: Value) -> Result<(String, GrantVersion)> {
    let token = renewed["access_token"].as_str().filter(|t| !t.is_empty()).map(str::to_owned).context("Missing access token")?;
    renewed["grant"] = json!(grant(state));
    renewed["refresh_generation"] = json!(crate::provider::new_grant_identity());
    let version = GrantVersion::read(&renewed);
    store.edit(|saved| {
        ensure!(saved.get(id) == Some(state),
            "{} was signed out while its session was being renewed", name(id));
        saved.insert(id.into(), renewed);
        Ok(())
    })?;
    Ok((token, version))
}

async fn refresh(id: &str, state: Value) -> Result<Value> {
    let refresh = state["refresh_token"].as_str().filter(|t| !t.is_empty()).context("The session expired. Sign in again in Settings › Accounts")?.to_owned();
    let client = client(id)?;
    let refresh_secret = refresh.clone();
    let (url, form): (String, Vec<(&str, String)>) = match id {
        "openai-codex" => (CODEX_TOKEN_URL.into(), vec![("grant_type", "refresh_token".into()), ("refresh_token", refresh), ("client_id", CODEX_CLIENT_ID.into())]),
        "xai-oauth" => (match state["token_endpoint"].as_str() { Some(e) => https_on(e, "x.ai")?, None => xai_token_endpoint(&client).await? },
            vec![("grant_type", "refresh_token".into()), ("client_id", XAI_CLIENT_ID.into()), ("refresh_token", refresh)]),
        "minimax-oauth" => (minimax_url("token"), vec![("grant_type", "refresh_token".into()), ("client_id", MINIMAX_CLIENT_ID.into()), ("refresh_token", refresh)]),
        _ => bail!("This account cannot be refreshed here"),
    };
    let response = client.post(url).header("Accept", "application/json").form(&form).send().await
        .map_err(|error| crate::privacy::redacted_request_error("Token refresh failed", error, &[refresh_secret.as_str()]))?;
    ensure!(response.status().is_success(), "Token refresh returned HTTP {}. Sign in again in Settings › Accounts", response.status());
    let body: Value = response.json().await?;
    if id == "minimax-oauth" {
        Ok(json!({"access_token":body["access_token"],"refresh_token":body["refresh_token"].as_str().or(state["refresh_token"].as_str()),"expires_at":expiry_unix(body["expired_in"].as_i64().unwrap_or(3600))}))
    } else { token_state(&body, Some(&state), json!({})) }
}

async fn qwen_token() -> Result<String> {
    let path = qwen_creds_path().context("No home directory")?;
    let mut creds: Value = serde_json::from_slice(&std::fs::read(&path).context("Sign in with the Qwen CLI first (run `qwen` in the terminal)")?)?;
    let expiry_ms = creds["expiry_date"].as_i64().unwrap_or(0);
    if expiry_ms / 1000 > now() + 120 { return creds["access_token"].as_str().map(str::to_owned).context("Missing Qwen access token"); }
    let refresh = creds["refresh_token"].as_str().context("The Qwen session expired. Run `qwen` to sign in again")?.to_owned();
    let body: Value = client("qwen-oauth")?.post(QWEN_TOKEN_URL).header("Accept", "application/json").form(&[("grant_type", "refresh_token"), ("refresh_token", refresh.as_str()), ("client_id", QWEN_CLIENT_ID)])
        .send().await.map_err(|error| crate::privacy::redacted_request_error("Qwen token refresh failed", error, &[refresh.as_str()]))?
        .error_for_status().context("Qwen token refresh failed")?.json().await?;
    let access = body["access_token"].as_str().context("Qwen returned no access token")?.to_owned();
    creds["access_token"] = json!(access);
    if let Some(r) = body["refresh_token"].as_str() { creds["refresh_token"] = json!(r); }
    creds["expiry_date"] = json!((now() + body["expires_in"].as_i64().unwrap_or(3600)) * 1000);
    std::fs::write(&path, serde_json::to_vec_pretty(&creds)?)?;
    Ok(access)
}

/// Fill in a signed-in account's token for a chat pointed at its inference URL.
pub(crate) async fn resolve(config: Config) -> Result<Config> {
    resolve_with(config, access_token).await
}

pub(crate) async fn resolve_with<F, Fut>(mut config: Config, token: F) -> Result<Config>
where
    F: FnOnce(&'static str) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    if !config.api_key.trim().is_empty() { return Ok(config); }
    if let Some(provider) = for_base_url(&config.base_url) { config.api_key = token(provider.id).await?; }
    Ok(config)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn oauth_clients() -> [Client; 2] {
        [client("openai-codex").unwrap(), client("minimax-oauth").unwrap()]
    }

    #[tokio::test]
    async fn xai_refresh_rejects_a_stored_endpoint_outside_the_provider_origin() {
        let state = json!({"refresh_token": "fixture", "token_endpoint": "https://example.invalid/token"});
        let error = refresh("xai-oauth", state).await.unwrap_err();
        assert_eq!(error.to_string(), "Unexpected sign-in page origin");
    }

    #[tokio::test]
    async fn refresh_requires_a_token_and_only_minimax_follows_its_redirects() {
        let account = reqwest::Url::parse("https://account.minimax.io/oauth/token").unwrap();
        for id in ["openai-codex", "xai-oauth", "minimax-oauth"] {
            let error = refresh(id, json!({})).await.unwrap_err();
            assert_eq!(error.to_string(), "The session expired. Sign in again in Settings › Accounts");
            assert_eq!(follow_redirect(id, &account, 2), id == "minimax-oauth");
        }
        assert!(follow_redirect("minimax-oauth", &reqwest::Url::parse("https://minimax.io").unwrap(), 1));
        assert!(!follow_redirect("minimax-oauth", &account, 3));
        for url in ["http://account.minimax.io", "https://notminimax.io"] {
            assert!(!follow_redirect("minimax-oauth", &reqwest::Url::parse(url).unwrap(), 1));
        }
    }

    tokio::task_local! { pub(super) static QWEN_FIXTURE: PathBuf; }
    tokio::task_local! { pub(super) static MINIMAX_FIXTURE: String; }

    #[tokio::test]
    async fn minimax_rejects_refused_codes_and_refreshes_with_a_nonempty_token() {
        use axum::{Form, Json, Router, routing::post};
        type Fields = BTreeMap<String, String>;
        assert_eq!(minimax_url("code"), "https://api.minimax.io/oauth/code");
        let app = Router::new()
            .route("/oauth/code", post(|Form(fields): Form<Fields>| async move {
                Json(json!({"state":fields["state"], "verification_uri":"https://account.minimax.io/verify",
                    "user_code":"fixture-code", "interval":1000}))
            }))
            .route("/oauth/token", post(|Form(fields): Form<Fields>| async move {
                match fields["grant_type"].as_str() {
                    "urn:ietf:params:oauth:grant-type:user_code" => {
                        assert_eq!(fields["user_code"], "fixture-code");
                        Json(json!({"status":"error"}))
                    }
                    "refresh_token" => {
                        assert_eq!(fields["refresh_token"], "fixture-refresh");
                        Json(json!({"access_token":"fixture-renewed", "expired_in":3600}))
                    }
                    _ => panic!("unexpected grant type"),
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let portal = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        MINIMAX_FIXTURE.scope(portal, async {
            let id = "minimax-oauth";
            let login = begin(id).await.unwrap();
            assert_eq!(login.verification_url, "https://account.minimax.io/verify");
            assert_eq!(login.user_code, "fixture-code");
            assert_eq!(login.interval, 1);
            let error = tokio::time::timeout(Duration::from_secs(5), login.finish(CancellationToken::new()))
                .await.expect("MiniMax refusal should stop polling").unwrap_err();
            assert_eq!(error.to_string(), "MiniMax reported an error. Try again later.");
            let error = refresh(id, json!({"refresh_token":""})).await.unwrap_err();
            assert_eq!(error.to_string(), "The session expired. Sign in again in Settings › Accounts");
            let renewed = refresh(id, json!({"refresh_token":"fixture-refresh"})).await.unwrap();
            assert_eq!(renewed["access_token"], "fixture-renewed");
            assert_eq!(renewed["refresh_token"], "fixture-refresh");
        }).await;
    }

    #[tokio::test]
    async fn qwen_uses_an_unexpired_cli_token_without_refreshing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth_creds.json");
        let creds = json!({"access_token":"qwen-fixture","expiry_date":(now() + 3600) * 1000});
        std::fs::write(&path, creds.to_string()).unwrap();
        QWEN_FIXTURE.scope(path.clone(), async {
            assert_eq!(qwen_creds_path().as_ref(), Some(&path));
            assert_eq!(qwen_token().await.unwrap(), "qwen-fixture");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), creds.to_string());
        }).await;
    }

    #[tokio::test]
    async fn account_clients_do_not_forward_sign_in_outside_allowed_hosts() {
        for http in oauth_clients() { check_oauth_client(http).await; }
    }

    pub(crate) async fn check_oauth_client(client: Client) {
        use axum::{Router, http::HeaderMap, routing::post};
        let app = Router::new().route("/login", post(|headers: HeaderMap| async move {
            (axum::http::StatusCode::TEMPORARY_REDIRECT, [("location", "/other")],
                headers.get("user-agent").map_or("", |h| h.to_str().unwrap()).to_owned())
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/login", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = client.post(&url).send().await.unwrap();
        assert_eq!(response.status().as_u16(), 307);
        assert_eq!(response.text().await.unwrap(), concat!("Mercury/", env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test]
    async fn managed_routes_resolve_only_their_own_oauth_credentials() {
        for account in CATALOG.iter().filter(|account| for_base_url(account.base_url).is_some()) {
            let original = Config {
                kind: Default::default(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
                base_url: account.base_url.into(),
                model: account.default_model.into(),
                api_key: String::new(),
            };
            let resolved = resolve_with(original.clone(), |id| {
                assert_eq!(id, account.id);
                std::future::ready(Ok("subscription-fixture-token".into()))
            }).await.unwrap();
            assert_eq!(resolved.api_key, "subscription-fixture-token");
            assert_eq!(resolved.base_url, original.base_url);
            assert_eq!(resolved.model, original.model);
        }
        let managed = CATALOG.iter().find(|account| for_base_url(account.base_url).is_some()).unwrap();
        for base_url in [managed.base_url, "http://127.0.0.1:12345/v1"] {
            let original = Config {
                kind: Default::default(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
                base_url: base_url.into(), model: "fixture-model".into(), api_key: "explicit-fixture-key".into(),
            };
            let resolved = resolve_with(original, |_| {
                std::future::ready(Err(anyhow::anyhow!("Explicit keys must not resolve an account")))
            }).await.unwrap();
            assert_eq!(resolved.api_key, "explicit-fixture-key");
        }
        let custom = Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:12345/v1".into(), model: "fixture-model".into(), api_key: String::new(),
        };
        let resolved = resolve_with(custom, |_| {
            std::future::ready(Err(anyhow::anyhow!("Custom endpoints must not borrow an account")))
        }).await.unwrap();
        assert!(resolved.api_key.is_empty());
    }

    #[test]
    fn catalog_matches_the_electron_accounts_list() {
        let ids: Vec<_> = CATALOG.iter().map(|p| p.id).collect();
        assert_eq!(ids, ["openai-codex", "qwen-oauth", "minimax-oauth", "xai-oauth", "anthropic", "claude-code"]);
        assert_eq!(for_base_url("https://api.x.ai/v1/").map(|p| p.id), Some("xai-oauth"));
        assert_eq!(for_base_url("https://chatgpt.com/backend-api/codex").map(|p| p.id), Some("openai-codex"));
        assert!(for_base_url("https://api.anthropic.com/v1").is_none(), "Anthropic stays an API-key provider here");
        assert_eq!(s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "RFC 7636 vector");
        assert!(https_on("https://accounts.x.ai/device?c=1", "x.ai").is_ok() && https_on("https://x.ai.evil.com/", "x.ai").is_err() && https_on("http://x.ai/", "x.ai").is_err());
        assert_eq!(expiry_unix(1_900_000_000_000), 1_900_000_000);
        let state = token_state(&json!({"access_token":"a","expires_in":60}), Some(&json!({"refresh_token":"r","token_endpoint":"e"})), json!({})).unwrap();
        assert_eq!((state["refresh_token"].as_str(), state["token_endpoint"].as_str()), (Some("r"), Some("e")));
    }
    fn temp_store(dir: &std::path::Path) -> Store {
        Store { path: dir.join("accounts-oauth.json"), cli_home: Some(dir.join("cli")) }
    }
    fn renewed() -> Value { json!({"access_token":"new","refresh_token":"r-2","expires_at":now() + 3600}) }
    fn cli_sign_in(dir: &std::path::Path, expires_at: i64) {
        std::fs::create_dir_all(dir.join("cli")).unwrap();
        std::fs::write(dir.join("cli/auth.json"), json!({"providers":{"openai-codex":{
            "access_token":"cli-token","refresh_token":"cli-refresh","expires_at":expires_at}}}).to_string()).unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_store_is_never_treated_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        cli_sign_in(dir.path(), now() + 3600);
        std::fs::write(&store.path, crate::secret::seal(dir.path(), "{not json").unwrap()).unwrap();
        let before = std::fs::read(&store.path).unwrap();
        assert!(store.save("xai-oauth", json!({"access_token":"x"})).is_err());
        assert_eq!(std::fs::read(&store.path).unwrap(), before, "the other saved accounts are not replaced");
        let error = token_from(&store, "openai-codex", |_, _| async { Ok(renewed()) }).await.unwrap_err();
        assert!(format!("{error:#}").contains("could not be read"), "no fall back to the CLI's account: {error:#}");
    }

    #[tokio::test]
    async fn concurrent_requests_spend_a_rotating_refresh_token_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        store.save("openai-codex", json!({"access_token":"old","refresh_token":"r-1","expires_at":0})).unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refresh = |calls: std::sync::Arc<std::sync::atomic::AtomicUsize>| move |_: String, state: Value| async move {
            assert_eq!(state["refresh_token"], "r-1");
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            sleep(Duration::from_millis(300)).await;
            Ok(renewed())
        };
        let (a, b) = tokio::join!(
            token_from(&store, "openai-codex", refresh(calls.clone())),
            token_from(&store, "openai-codex", refresh(calls.clone())),
        );
        assert_eq!((a.unwrap().as_str(), b.unwrap().as_str()), ("new", "new"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(store.read().unwrap()["openai-codex"]["refresh_token"], "r-2");
    }

    #[tokio::test]
    async fn rejected_unexpired_credentials_reuse_one_serialized_refresh() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        let id = "openai-codex";
        // A legacy sign-in has no saved grant ID. Its first rotation preserves its identity.
        store.edit(|saved| {
            saved.insert(id.into(), json!({"access_token":"old","refresh_token":"r-1","expires_at":now() + 3600}));
            Ok(())
        }).unwrap();
        let before = store.read().unwrap();
        let grant = GrantVersion::read(&before[id]);
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh = |calls: Arc<AtomicUsize>| move |_: String, state: Value| async move {
            assert_eq!(state["refresh_token"], "r-1");
            calls.fetch_add(1, Ordering::SeqCst);
            sleep(Duration::from_millis(20)).await;
            Ok(renewed())
        };
        let (first, second) = tokio::join!(
            recover_credential(&store, id, &grant, "old", refresh(calls.clone())),
            recover_credential(&store, id, &grant, "old", refresh(calls.clone())),
        );
        assert_eq!(first.unwrap().as_deref(), Some("new"));
        assert_eq!(second.unwrap().as_deref(), Some("new"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.read().unwrap()[id]["grant"], grant.grant);
    }

    #[tokio::test]
    async fn same_bearer_renewal_is_exchanged_once_across_waiters_and_reopen() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let first = temp_store(dir.path());
        let second = temp_store(dir.path());
        let id = "managed-fixture";
        let bearer = "same-fixture";
        let never = |_: String, _: Value| async { panic!("unexpected credential exchange") };
        first.save(id, json!({"access_token":bearer,"refresh_token":"first","expires_at":now() + 600})).unwrap();
        let (a, before) = credential_from(&first, id, never).await.unwrap();
        let (b, waiting) = credential_from(&second, id, never).await.unwrap();
        let (before, waiting) = (before.unwrap(), waiting.unwrap());
        let calls = AtomicUsize::new(0);
        let expiry = now() + 3600;
        let renew = |_: String, state: Value| {
            let calls = &calls;
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                assert!(state["refresh_token"] == "first");
                tokio::task::yield_now().await;
                Ok(json!({"access_token":bearer,"refresh_token":"second","expires_at":expiry}))
            }
        };
        let (one, two) = tokio::join!(
            recover_credential(&first, id, &before, &a, renew),
            recover_credential(&second, id, &waiting, &b, renew),
        );
        assert!(one.unwrap().is_none() && two.unwrap().is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let reopened = temp_store(dir.path());
        let saved = &reopened.read().unwrap()[id];
        assert!(saved["access_token"] == bearer && saved["refresh_token"] == "second");
        assert_eq!(saved["expires_at"], expiry);
        assert!(recover_credential(&reopened, id, &waiting, bearer, never).await.unwrap().is_none());
        let (_, current) = credential_from(&reopened, id, never).await.unwrap();
        let current = current.unwrap();
        assert!(current.grant == before.grant);
        assert!(current.generation != before.generation);
    }

    #[tokio::test]
    async fn expiry_returns_the_committed_generation_and_a_later_rejection_can_renew_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        let id = "managed-fixture";
        store.save(id, json!({"access_token":"expired","refresh_token":"first","expires_at":0})).unwrap();
        let (key, version) = credential_from(&store, id, |_, _| async { Ok(renewed()) }).await.unwrap();
        let version = version.unwrap();
        let saved = store.read().unwrap();
        assert!(saved[id]["refresh_generation"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(version.generation == GrantVersion::read(&saved[id]).generation);
        let replacement = recover_credential(&store, id, &version, &key, |_, state| async move {
            assert!(state["refresh_token"] == "r-2");
            Ok(json!({"access_token":"replacement","refresh_token":"third","expires_at":now() + 3600}))
        }).await.unwrap();
        assert!(replacement.as_deref() == Some("replacement"));
        let latest = store.read().unwrap();
        assert!(version.grant == grant(&latest[id]));
        assert!(version.generation != GrantVersion::read(&latest[id]).generation);
    }

    #[tokio::test]
    async fn recovery_recognizes_older_writers_and_identical_renewals() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        let id = "managed-fixture";
        let never = |_: String, _: Value| async { panic!("unexpected credential exchange") };
        for (field, value) in [
            ("access_token", json!("other")),
            ("refresh_token", json!("rotated")),
            ("expires_at", json!(now() + 7200)),
        ] {
            store.save(id, json!({"access_token":"old","refresh_token":"first","expires_at":now() + 3600})).unwrap();
            let (key, version) = credential_from(&store, id, never).await.unwrap();
            store.edit(|saved| {
                saved.get_mut(id).unwrap()[field] = value;
                Ok(())
            }).unwrap();
            let peer = recover_credential(&store, id, &version.unwrap(), &key, never).await.unwrap();
            if field == "access_token" {
                assert!(peer.as_deref() == Some("other"));
            } else {
                assert!(peer.is_none());
            }
        }

        let (key, version) = credential_from(&store, id, never).await.unwrap();
        let version = version.unwrap();
        let same = recover_credential(&store, id, &version, &key, |_, state| async move { Ok(state) }).await.unwrap();
        assert!(same.is_none());
        assert!(recover_credential(&store, id, &version, &key, never).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn forced_recovery_ignores_a_different_sign_in_and_borrowed_cli_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        let id = "openai-codex";
        let original = json!({"access_token":"old","refresh_token":"r-1","expires_at":now() + 3600});
        store.save(id, original.clone()).unwrap();
        let expected = GrantVersion::read(&store.read().unwrap()[id]);
        // Replacing the sign-in invalidates the recovery even if its token strings happen to match.
        store.save(id, original).unwrap();
        let unexpected = |_: String, _: Value| async { panic!("refreshed a different sign-in") };
        assert_eq!(recover_credential(&store, id, &expected, "old", unexpected).await.unwrap(), None);
        store.edit(|saved| Ok(saved.remove(id))).unwrap();
        cli_sign_in(dir.path(), now() + 3600);
        let (key, grant) = credential_from(&store, id, unexpected).await.unwrap();
        assert_eq!(key, "cli-token");
        assert!(grant.is_none());
        assert_eq!(recover_credential(&store, id, &expected, "cli-token", unexpected).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_refresh_finishing_after_sign_out_does_not_restore_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        store.save("openai-codex", json!({"access_token":"old","refresh_token":"r-1","expires_at":0})).unwrap();
        let signed_out = &store;
        let result = token_from(&store, "openai-codex", |_, _| async move {
            signed_out.edit(|saved| Ok(saved.remove("openai-codex"))).unwrap();
            Ok(renewed())
        }).await;
        assert!(result.is_err());
        assert!(store.read().unwrap().get("openai-codex").is_none());
    }

    #[tokio::test]
    async fn a_borrowed_cli_sign_in_is_used_but_never_refreshed_here() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(dir.path());
        cli_sign_in(dir.path(), now() + 3600);
        let never = |_: String, _: Value| async { Err::<Value, _>(anyhow::anyhow!("refreshed a CLI grant")) };
        assert_eq!(token_from(&store, "openai-codex", never).await.unwrap(), "cli-token");
        cli_sign_in(dir.path(), now() - 10);
        let error = token_from(&store, "openai-codex", never).await.unwrap_err();
        assert!(error.to_string().contains("Run the upstream CLI"), "{error:#}");
        assert!(!store.path.exists(), "the CLI's grant is not copied into this store");
    }

    /// Network: each device-code provider issues a user code. `cargo test -- --ignored live_begin`
    #[tokio::test] #[ignore = "starts real device logins with OpenAI, xAI and MiniMax"]
    async fn live_begin_each_device_login() {
        for id in ["openai-codex", "xai-oauth", "minimax-oauth"] {
            match begin(id).await { Ok(l) => eprintln!("{id}: {} code={}", l.verification_url, l.user_code.len()), Err(e) => eprintln!("{id}: ERROR {e:#}") }
        }
    }
}
