//! Authentication for the local owner and the explicitly published Webapp.
use super::*;
use axum::{
    extract::FromRequestParts,
    http::{HeaderValue, request::Parts, uri::Authority},
    response::{Html, Redirect},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use std::net::IpAddr;

pub(super) mod mercury;
use crate::{stock_plugins::TeamsPlugin, teams::TeamsPolicy};
use reliquary_governance::PolicyActor;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Audience {
    Local,
    Remote,
}

pub(super) struct Access {
    pub audience: Audience,
    identity: Identity,
    pub revoked: Option<CancellationToken>,
    expires: Option<Instant>,
}

impl Access {
    pub(super) fn verified_identity(&self) -> Option<&mercury::VerifiedLogin> {
        self.identity.verified.as_ref()
    }

    pub(super) fn member(&self) -> Option<PolicyActor> {
        self.identity.member
    }

    /// The actor an HTTP request speaks for. A run route already refuses members,
    /// so this is either the local operator or one verified account.
    pub(super) fn effect_actor(&self) -> crate::permissions::EffectActor {
        crate::permissions::EffectActor::operator(
            self.identity.verified.as_ref().map(|login| crate::permissions::EffectActor::account(login.identity())),
        )
    }
}

#[derive(Clone)]
struct Identity {
    provider: &'static str,
    user: String,
    label: String,
    expires_at: u64,
    verified: Option<mercury::VerifiedLogin>,
    member: Option<PolicyActor>,
}

impl Identity {
    fn value(&self) -> Value {
        let mut value = json!({"user_id":self.user,"display_name":self.label,"email":"","org_id":"",
            "provider":self.provider,"expires_at":self.expires_at});
        if let Some(member) = self.member {
            value["member_id"] = json!(member.member());
            value["policy_profile_id"] = json!(member.profile());
        }
        if let Some(verified) = &self.verified {
            value["issuer"] = json!(verified.identity().issuer);
            value["subject"] = json!(verified.identity().subject);
        }
        value
    }
}

impl Access {
    /// The local owner and the deployment token may change gateway settings.
    /// Password- or OAuth-derived sessions stay read-only.
    pub(super) fn provider_admin(&self) -> bool {
        self.member().is_none() && matches!(self.identity.provider, "loopback" | "session-token")
    }
}

impl FromRequestParts<Arc<Shared>> for Access {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        shared: &Arc<Shared>,
    ) -> std::result::Result<Self, Response> {
        let Some(ConnectInfo(peer)) = parts.extensions.get::<ConnectInfo<SocketAddr>>() else {
            return Err(StatusCode::FORBIDDEN.into_response());
        };
        shared.auth.authorize(
            &shared.token,
            shared.address,
            &parts.headers,
            *peer,
        )
    }
}

#[derive(Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    dashboard: DashboardConfig,
    #[serde(default)]
    webapp: WebappConfig,
}
#[derive(Default, Deserialize)]
struct DashboardConfig {
    #[serde(default)]
    basic_auth: BasicConfig,
    #[serde(default)]
    session_token_auth: TokenConfig,
}
#[derive(Default, Deserialize)]
struct WebappConfig {
    public_url: Option<String>,
}
#[derive(Default, Deserialize)]
struct TokenConfig {
    enabled: Option<bool>,
}
#[derive(Default, Deserialize)]
struct BasicConfig {
    username: Option<String>,
    password: Option<String>,
    password_hash: Option<String>,
    session_ttl_seconds: Option<u64>,
}

struct Password {
    username: String,
    params: scrypt::Params,
    salt: Vec<u8>,
    derived: Vec<u8>,
    ttl: Duration,
}

impl Password {
    fn load(config: BasicConfig) -> Result<Option<Self>> {
        let username = setting("MERCURY_DASHBOARD_BASIC_AUTH_USERNAME", config.username)?;
        let env_password = setting("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD", None)?;
        let password_hash = setting(
            "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH",
            config.password_hash,
        )?;
        // An empty config password must not become a valid empty-password
        // credential (the env path already filters empties via `setting`).
        let password = env_password
            .clone()
            .or(config.password.filter(|value| !value.is_empty()));
        let Some(username) = username.filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if password.is_none() && password_hash.is_none() {
            return Ok(None);
        }
        let ttl = setting("MERCURY_DASHBOARD_BASIC_AUTH_TTL_SECONDS", None)?
            .map(|s| s.parse::<u64>().context("Invalid MERCURY_DASHBOARD_BASIC_AUTH_TTL_SECONDS")).transpose()?
            .or(config.session_ttl_seconds)
            .unwrap_or(43_200)
            .clamp(60, 2_592_000);
        let (params, salt, derived) = if let Some(encoded) =
            password_hash.filter(|_| env_password.is_none())
        {
            let mut fields = encoded.split('$');
            let parse = |value: Option<&str>| value.and_then(|s| s.parse::<u32>().ok());
            let scheme = fields.next();
            let n = parse(fields.next());
            let r = parse(fields.next());
            let p = parse(fields.next());
            let salt = fields.next().and_then(|s| STANDARD.decode(s).ok());
            let dk = fields.next().and_then(|s| STANDARD.decode(s).ok());
            let (Some(n), Some(r), Some(p), Some(salt), Some(dk)) = (n, r, p, salt, dk) else {
                anyhow::bail!("Invalid dashboard.basic_auth.password_hash");
            };
            ensure!(
                scheme == Some("scrypt")
                    && fields.next().is_none()
                    && n.is_power_of_two()
                    && n >= 2
                    && r > 0
                    && p > 0
                    && u64::from(n) * u64::from(r) <= 262_144
                    && u64::from(n) * u64::from(r) * u64::from(p) <= 524_288
                    && (16..=64).contains(&dk.len())
                    && (8..=128).contains(&salt.len()),
                "Invalid or unsupported dashboard.basic_auth.password_hash"
            );
            (
                scrypt::Params::new(n.ilog2() as u8, r, p, dk.len())
                    .map_err(|_| invalid_password_hash())?,
                salt,
                dk,
            )
        } else {
            derive_password(&password.context("Missing dashboard password")?)?
        };
        Ok(Some(Self {
            username,
            params,
            salt,
            derived,
            ttl: Duration::from_secs(ttl),
        }))
    }

    fn verify(&self, username: &str, password: &str) -> bool {
        let mut actual = vec![0; self.derived.len()];
        let derived = scrypt::scrypt(password.as_bytes(), &self.salt, &self.params, &mut actual);
        let username_ok = same_secret(username, &self.username);
        let password_ok =
            subtle::ConstantTimeEq::ct_eq(actual.as_slice(), self.derived.as_slice()).into();
        derived.is_ok() && username_ok && password_ok
    }
}

pub(crate) fn password_overridden() -> bool {
    [
        "MERCURY_DASHBOARD_BASIC_AUTH_USERNAME",
        "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD",
        "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH",
    ]
    .iter()
    .any(|key| mercury_engine::environment::var_os(key).is_some())
}

fn derive_password(password: &str) -> Result<(scrypt::Params, Vec<u8>, Vec<u8>)> {
    let params = scrypt::Params::new(14, 8, 1, 32).map_err(|_| invalid_password_hash())?;
    let mut salt = vec![0; 16];
    random()
        .fill(&mut salt)
        .map_err(|_| anyhow::anyhow!("System randomness unavailable"))?;
    let mut derived = vec![0; 32];
    scrypt::scrypt(password.as_bytes(), &salt, &params, &mut derived)
        .map_err(|_| invalid_password_hash())?;
    Ok((params, salt, derived))
}

pub(crate) fn encode_password(password: &str) -> Result<String> {
    let (params, salt, derived) = derive_password(password)?;
    Ok(format!(
        "scrypt${}${}${}${}${}",
        1u32 << params.log_n(),
        params.r(),
        params.p(),
        STANDARD.encode(salt),
        STANDARD.encode(derived)
    ))
}

fn invalid_password_hash() -> anyhow::Error {
    anyhow::anyhow!("Invalid dashboard password hash parameters")
}

fn setting(key: &str, configured: Option<String>) -> Result<Option<String>> {
    Ok(mercury_engine::environment::nonempty(key)?.or(configured)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty()))
}

struct Published {
    host: Authority,
    origin: String,
    prefix: String,
}

impl Published {
    fn matches_host(&self, host: &Authority) -> bool {
        host.host().eq_ignore_ascii_case(self.host.host())
            && host.port_u16().unwrap_or(443) == self.host.port_u16().unwrap_or(443)
    }
}

#[derive(Clone)]
struct LoginSession {
    identity: Identity,
    expires: Instant,
    revoked: CancellationToken,
    audience: Audience,
}

impl LoginSession {
    fn live(&self) -> bool {
        self.expires > Instant::now() && !self.revoked.is_cancelled()
    }

    fn access(&self) -> Access {
        Access {
            audience: self.audience,
            identity: self.identity.clone(),
            revoked: Some(self.revoked.clone()),
            expires: self.identity.verified.as_ref().map(|_| self.expires),
        }
    }
}
struct NativeRequest {
    challenge: String,
    redirect: reqwest::Url,
    state: String,
    expires: Instant,
}
struct Code {
    challenge: String,
    expires: Instant,
}

/// Failed sign-in attempts are throttled per window: password guesses and
/// deployment-token guesses share the limit shape but keep separate counters.
const LOGIN_ATTEMPT_LIMIT: usize = 10;
const LOGIN_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
struct SignIns {
    browser: HashMap<String, LoginSession>,
    native: HashMap<String, LoginSession>,
    refresh: HashMap<String, RefreshGrant>,
    pending: HashMap<String, NativeRequest>,
    codes: HashMap<String, Code>,
    attempts: VecDeque<Instant>,
    token_attempts: VecDeque<Instant>,
    mercury: HashMap<String, mercury::Challenge>,
    handoffs: HashMap<String, mercury::Handoff>,
    pending_members: HashMap<String, mercury::PendingMember>,
}

impl SignIns {
    fn prune(&mut self) {
        let now = Instant::now();
        self.browser.retain(|_, session| session.live());
        self.native.retain(|_, session| session.live());
        self.refresh.retain(|_, grant| grant.expires > now);
        self.pending.retain(|_, request| request.expires > now);
        self.codes.retain(|_, code| code.expires > now);
        self.mercury.retain(|_, challenge| challenge.live());
        self.handoffs.retain(|_, handoff| handoff.live());
        self.pending_members.retain(|_, account| account.live());
    }
}

struct RefreshGrant {
    expires: Instant,
    // The access token this grant issued; a refresh retires it.
    access: String,
    identity: Identity,
    audience: Audience,
    revoked: CancellationToken,
    session_ttl: Duration,
}

pub(super) struct Auth {
    published: Option<Published>,
    deployment_token: Option<String>,
    password: Option<Arc<Password>>,
    /// Explicit opt-in to serve non-loopback TCP peers (see `Audience::Remote`).
    allow_remote: bool,
    cookie: String,
    oauth: mercury::OAuth,
    pub(super) teams: TeamsPolicy,
    sign_ins: StdMutex<SignIns>,
}

/// The dashboard session token must be 32-512 printable ASCII characters
/// without spaces. Enforced in every mode: a token accepted locally today
/// must not become a weak remote credential when the listener goes remote.
fn validate_dashboard_session_token(token: &str) -> Result<()> {
    ensure!(
        (32..=512).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()),
        "Invalid dashboard session token: requires 32-512 printable ASCII characters without spaces"
    );
    Ok(())
}

fn dashboard_token_from_file(path: &str) -> Result<String> {
    let metadata =
        fs::metadata(path).context("Could not read dashboard session token file")?;
    ensure!(
        metadata.is_file(),
        "Dashboard session token path must be a regular file: {path}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "Dashboard session token file permissions must be private (chmod 600 {path})"
        );
    }
    Ok(fs::read_to_string(path)
        .context("Could not read dashboard session token file")?
        .trim_start_matches('\u{feff}')
        .trim()
        .to_owned())
}

fn resolve_dashboard_token(raw: &str, local_token: &str) -> Result<String> {
    let token = match raw.strip_prefix("file:") {
        Some(path) => dashboard_token_from_file(path)?,
        None => raw.to_owned(),
    };
    validate_dashboard_session_token(&token)?;
    ensure!(
        !same_secret(&token, local_token),
        "Dashboard and native owner tokens must differ"
    );
    Ok(token)
}

impl Auth {
    pub(super) fn deployment_secret(&self) -> Option<&str> {
        self.deployment_token.as_deref()
    }

    /// Remote exposure requires a credential a remote client can present.
    pub(super) fn has_remote_credential(&self) -> bool {
        self.deployment_token.is_some() || self.password.is_some()
    }

    pub(super) fn load(
        root: &Path,
        local_token: &str,
        address: SocketAddr,
        allow_remote: bool,
        teams_plugin: Option<TeamsPlugin>,
        #[cfg(test)] oauth_fixture: Option<&str>,
    ) -> Result<Self> {
        let config: ConfigFile = match File::open(root.join("config.yaml")) {
            Ok(file) => serde_yaml::from_reader::<_, Option<ConfigFile>>(file)
                .map_err(|_| anyhow::anyhow!("Could not parse dashboard settings in config.yaml"))?
                .unwrap_or_default(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ConfigFile::default(),
            Err(error) => return Err(error).context("Could not open profile config.yaml"),
        };
        let published = setting("MERCURY_DASHBOARD_PUBLIC_URL", config.webapp.public_url)?
            .map(|raw| -> Result<Published> {
                let parsed = reqwest::Url::parse(&raw)
                    .map_err(|_| anyhow::anyhow!("Invalid Webapp public URL"))?;
                ensure!(
                    parsed.scheme() == "https"
                        && parsed.host_str().is_some()
                        && parsed.username().is_empty()
                        && parsed.password().is_none()
                        && parsed.query().is_none()
                        && parsed.fragment().is_none(),
                    "The Webapp public URL must be an HTTPS origin with an optional mount path"
                );
                let origin = parsed.origin().ascii_serialization();
                let host: Authority = origin["https://".len()..].parse()?;
                ensure!(
                    !local_host(&host, address),
                    "The Webapp public authority must differ from the local listener"
                );
                let prefix = parsed.path().trim_end_matches('/').to_owned();
                ensure!(
                    prefix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(&b))
                        && !prefix.contains("//"),
                    "Invalid Webapp mount path"
                );
                Ok(Published {
                    host,
                    origin,
                    prefix,
                })
            })
            .transpose()?;
        let deployment_token = if config.dashboard.session_token_auth.enabled == Some(false) {
            None
        } else {
            setting("MERCURY_DASHBOARD_SESSION_TOKEN", None)?
                .map(|token| resolve_dashboard_token(&token, local_token))
                .transpose()?
        };
        let password = Password::load(config.dashboard.basic_auth)?.map(Arc::new);
        let oauth = mercury::OAuth::load(
            root,
            #[cfg(test)]
            oauth_fixture,
        )?;
        ensure!(
            published.is_none()
                || deployment_token.is_some()
                || password.is_some()
                || oauth.configured(),
            "Configure dashboard authentication before setting a Webapp public URL"
        );
        let hash = digest::digest(&digest::SHA256, root.as_os_str().as_encoded_bytes());
        let suffix: String = hash.as_ref()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let cookie = format!("__Secure-hermes_session_at_{suffix}");
        Ok(Self {
            published,
            deployment_token,
            password,
            allow_remote,
            cookie,
            oauth,
            teams: TeamsPolicy::load(root, teams_plugin)?,
            sign_ins: StdMutex::new(SignIns::default()),
        })
    }

    pub(super) fn use_local_origin(&mut self) {
        self.published = None;
    }

    pub(super) fn audience(
        &self,
        local_address: SocketAddr,
        headers: &HeaderMap,
        peer: SocketAddr,
    ) -> std::result::Result<Audience, StatusCode> {
        let host = request_host(headers)?;
        let origin = if headers.contains_key(header::ORIGIN) {
            Some(one_header(headers, header::ORIGIN).ok_or(StatusCode::FORBIDDEN)?)
        } else {
            None
        };
        if !peer.ip().is_loopback() {
            // A non-loopback peer never reaches the local owner surface, even
            // when it copies a local Host header.
            if !self.allow_remote {
                return Err(StatusCode::FORBIDDEN);
            }
            // Browsers and WebSocket clients prove which authority they mean.
            // Native clients send no Origin.
            if origin.is_some_and(|origin| !remote_origin(origin, &host)) {
                return Err(StatusCode::FORBIDDEN);
            }
            return Ok(Audience::Remote);
        }
        if let Some(published) = &self.published
            && published.matches_host(&host)
        {
            if origin.is_none_or(|origin| origin == published.origin) {
                return Ok(Audience::Remote);
            }
        } else if local_host(&host, local_address)
            && origin.is_none_or(|origin| local_origin(origin, local_address))
        {
            // A proxy cannot use forwarded headers as proof of either audience.
            // Reject its claim to the local surface, even if its TCP peer is loopback.
            const FORWARDED: &[&str] = &[
                "forwarded",
                "x-forwarded-host",
                "x-forwarded-proto",
                "x-forwarded-for",
                "x-forwarded-port",
                "x-forwarded-prefix",
                "x-real-ip",
            ];
            if !FORWARDED.iter().any(|name| headers.contains_key(*name)) {
                return Ok(Audience::Local);
            }
        }
        Err(StatusCode::FORBIDDEN)
    }

    fn deployment_access(&self, token: &str) -> Option<Access> {
        let secret = self.deployment_secret()?;
        if !same_secret(token, secret) {
            return None;
        }
        Some(Access {
            audience: Audience::Remote,
            revoked: None,
            expires: None,
            identity: Identity {
                provider: "session-token",
                user: "deployment-token".into(),
                label: "Deployment session token".into(),
                expires_at: unix_seconds() + 86_400,
                verified: None,
                member: None,
            },
        })
    }

    /// Count one token guess (remote deployment token or local owner token)
    /// against the shared window. Returns
    /// true when the window is already exhausted; a throttled guess is not
    /// recorded, so throttled requests cannot extend their own throttle.
    /// Check and record happen under one lock so a concurrent burst cannot
    /// slip extra guesses past the limit.
    fn token_attempt(&self) -> bool {
        let mut sign_ins = lock(&self.sign_ins);
        sign_ins
            .token_attempts
            .retain(|t| t.elapsed() < LOGIN_ATTEMPT_WINDOW);
        if sign_ins.token_attempts.len() >= LOGIN_ATTEMPT_LIMIT {
            return true;
        }
        sign_ins.token_attempts.push_back(Instant::now());
        false
    }

    fn clear_token_attempts(&self) {
        lock(&self.sign_ins).token_attempts.clear();
    }

    fn native_session_access(&self, token: &str, audience: Audience) -> Option<Access> {
        let sign_ins = lock(&self.sign_ins);
        let session = sign_ins.native.get(token)?;
        (session.audience == audience && session.live()).then(|| session.access())
    }

    pub(super) fn authorize_stock_desktop_socket(
        &self,
        headers: &HeaderMap,
        peer: SocketAddr,
        token: &str,
    ) -> Option<Access> {
        let published = self.published.as_ref()?;
        if (!peer.ip().is_loopback() && !self.allow_remote)
            || one_header(headers, header::ORIGIN) != Some("file://")
            || !published.matches_host(&request_host(headers).ok()?)
        {
            return None;
        }
        if self.deployment_token.is_none() {
            return None;
        }
        if let Some(access) = self.deployment_access(token) {
            self.clear_token_attempts();
            return Some(access);
        }
        if self.token_attempt() {
            return None;
        }
        None
    }

    pub(super) fn authorize(
        &self,
        local_token: &str,
        local_address: SocketAddr,
        headers: &HeaderMap,
        peer: SocketAddr,
    ) -> std::result::Result<Access, Response> {
        let audience = self
            .audience(local_address, headers, peer)
            .map_err(IntoResponse::into_response)?;
        let credentials = credential_count(headers);
        if credentials > 1 {
            // A second dummy credential must not make guesses free: remote
            // deployment-token guesses and local owner-token guesses count
            // against the same window.
            let countable = match audience {
                Audience::Remote => self.deployment_token.is_some(),
                Audience::Local => credentials >= 1,
            };
            if countable && self.token_attempt() {
                return Err(error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Too many authentication attempts. Try again shortly.",
                ));
            }
            return Err(unauthorized());
        }
        if audience == Audience::Local && credentials == 1
            && header_token(headers).is_some_and(|token| same_secret(token, local_token))
        {
            self.clear_token_attempts();
            return Ok(Access {
                audience,
                revoked: None,
                expires: None,
                identity: Identity {
                    provider: "loopback",
                    user: "local".into(),
                    label: "Local".into(),
                    expires_at: 0,
                    verified: None,
                    member: None,
                },
            });
        }
        if credentials == 1
            && let Some(token) = header_token(headers)
        {
            let remote_deployment = audience == Audience::Remote && self.deployment_token.is_some();
            if remote_deployment && let Some(access) = self.deployment_access(token) {
                self.clear_token_attempts();
                return Ok(access);
            }
            // A proxy may supply Basic authorization alongside a deployment
            // header. Only a bearer credential can carry a native session.
            if headers.get(header::AUTHORIZATION)
                .is_some_and(|value| value.as_bytes().starts_with(b"Bearer "))
                && let Some(access) = self.native_session_access(token, audience)
            {
                self.require_session(&access.identity)?;
                return Ok(access);
            }
            if remote_deployment && self.token_attempt() {
                return Err(error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Too many authentication attempts. Try again shortly.",
                ));
            }
        } else if credentials == 0
            && audience == Audience::Remote
            && let Some(token) = self.read_cookie(headers, &self.cookie)
            && let Some(session) = lock(&self.sign_ins)
                .browser
                .get(token)
                .filter(|session| session.live())
        {
            self.require_session(&session.identity)?;
            return Ok(session.access());
        }
        // A failed local guess counts only at this final failure point,
        // after the owner-token check and the native-session lookup have
        // both missed, so an expired loopback native token counts once.
        if audience == Audience::Local
            && credentials == 1
            && header_token(headers).is_some()
            && self.token_attempt()
        {
            return Err(error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many authentication attempts. Try again shortly.",
            ));
        }
        Err(unauthorized())
    }

    fn require_session(&self, identity: &Identity) -> Result<(), Response> {
        use reliquary_governance::PolicyError;
        if let Some(member) = identity.member {
            return match self.teams.current(&member) {
                Ok(_) => Ok(()),
                Err(PolicyError::Denied) => Err(unauthorized()),
                Err(_) => Err(error(StatusCode::SERVICE_UNAVAILABLE, "Teams policy is unavailable")),
            };
        }
        if identity.verified.as_ref().is_none_or(|verified| self.oauth.admits(verified.identity())) {
            Ok(())
        } else {
            Err(unauthorized())
        }
    }

    fn admits(&self, identity: &Identity) -> bool {
        self.require_session(identity).is_ok()
    }

    pub(super) fn permits_ticket(&self, ticket: &Ticket) -> bool {
        match ticket.member() {
            Some(member) => self.teams.current(&member).is_ok(),
            None => ticket.verified_identity().is_none_or(|login| self.oauth.admits(login.identity())),
        }
    }

    pub(super) fn oauth_owner(&self) -> Option<mercury::VerifiedIdentity> {
        self.oauth.owner()
    }

    pub(super) fn is_oauth_owner(&self, identity: &mercury::VerifiedIdentity) -> bool {
        self.oauth.admits(identity)
    }

    pub(super) fn verified_login_is_live(&self, login: &mercury::VerifiedLogin) -> bool {
        let sessions = lock(&self.sign_ins);
        sessions.native.values().chain(sessions.browser.values()).any(|session| {
            session.live()
                && session.identity.verified.as_ref().is_some_and(|current| current == login)
                && self.admits(&session.identity)
        })
    }

    #[cfg(feature = "reliquary")]
    pub(super) fn current_verified_login(
        &self, saved: &mercury::VerifiedLogin,
    ) -> Option<mercury::VerifiedLogin> {
        if self.verified_login_is_live(saved) { return Some(saved.clone()); }
        let sessions = lock(&self.sign_ins);
        sessions.native.values().chain(sessions.browser.values()).filter_map(|session| {
            let login = session.identity.verified.as_ref()?;
            (session.live() && login.identity() == saved.identity() && self.admits(&session.identity)).then(|| login.clone())
        }).next()
    }

    pub(super) fn revoke_withdrawn_members(&self) {
        let mut sign_ins = lock(&self.sign_ins);
        let live = |identity: &Identity, cancelled: &CancellationToken| {
            if let Some(actor) = identity.member
                && matches!(self.teams.current(&actor), Err(reliquary_governance::PolicyError::Denied))
            {
                cancelled.cancel();
                return false;
            }
            true
        };
        sign_ins.native.retain(|_, session| live(&session.identity, &session.revoked));
        sign_ins.browser.retain(|_, session| live(&session.identity, &session.revoked));
        sign_ins.refresh.retain(|_, grant| live(&grant.identity, &grant.revoked));
    }

    pub(super) fn pending_members(&self) -> Vec<Value> {
        let mut sign_ins = lock(&self.sign_ins);
        sign_ins.prune();
        sign_ins.pending_members.iter().map(|(request, account)| {
            json!({"request":request,"identity":account.identity})
        }).collect()
    }

    pub(super) fn pending_member(&self, request: &str) -> Option<mercury::VerifiedIdentity> {
        let mut sign_ins = lock(&self.sign_ins);
        sign_ins.prune();
        sign_ins.pending_members.get(request).map(|account| account.identity.clone())
    }

    fn publication<'a>(
        &'a self,
        local_address: SocketAddr,
        headers: &HeaderMap,
        peer: SocketAddr,
    ) -> std::result::Result<&'a Published, Response> {
        match self.audience(local_address, headers, peer) {
            Ok(Audience::Remote) => self.published.as_ref().ok_or_else(|| {
                error(
                    StatusCode::NOT_FOUND,
                    "Remote sign-in requires a configured Webapp public URL",
                )
            }),
            Ok(Audience::Local) => Err(error(
                StatusCode::NOT_FOUND,
                "No remote sign-in on this authority",
            )),
            Err(status) => Err(status.into_response()),
        }
    }

    fn read_cookie<'a>(&self, headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        let mut values = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|h| h.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .filter_map(|(key, value)| (key == name).then_some(value));
        let value = values.next()?;
        values.next().is_none().then_some(value)
    }
}

fn request_host(headers: &HeaderMap) -> Result<Authority, StatusCode> {
    one_header(headers, header::HOST)
        .filter(|host| !host.contains('@'))
        .and_then(|host| host.parse().ok())
        .ok_or(StatusCode::FORBIDDEN)
}

fn local_host(host: &Authority, address: SocketAddr) -> bool {
    matches!(host.host(), "localhost" | "127.0.0.1" | "[::1]" | "::1")
        && host.port_u16() == Some(address.port())
}

fn private_owner(shared: &Shared, headers: &HeaderMap) -> bool {
    credential_count(headers) == 1
        && header_token(headers).is_some_and(|token| same_secret(token, &shared.token))
}
fn local_origin(origin: &str, address: SocketAddr) -> bool {
    matches!(origin, "file://" | "app://mercury" | "app://hermes")
        || matches!(
            origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"))
                .and_then(|s| s.parse::<Authority>().ok()), Some(host)
                if local_host(&host, address) && !host.as_str().contains('@')
        )
}
/// A remote browser or WebSocket client may only act on the authority it
/// addressed. Native clients send no Origin at all.
fn remote_origin(origin: &str, host: &Authority) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return false;
    }
    let Some(origin_host) = url.host_str() else {
        return false;
    };
    let port = host.port_u16().unwrap_or(match url.scheme() {
        "https" => 443,
        _ => 80,
    });
    origin_host
        .trim_matches(['[', ']'])
        .eq_ignore_ascii_case(host.host().trim_matches(['[', ']']))
        && url.port_or_known_default() == Some(port)
}
pub(super) fn credential_count(headers: &HeaderMap) -> usize {
    let authorization = headers.get_all(header::AUTHORIZATION);
    let count = authorization.iter().count();
    if count > 1 {
        return count;
    }
    // A proxy's HTTP Basic header is independent of the Mercury session header.
    let bearer = authorization
        .iter()
        .any(|value| value.to_str().is_ok_and(|s| s.starts_with("Bearer ")));
    usize::from(bearer) + headers.get_all("x-hermes-session-token").iter().count()
}

fn one_header(headers: &HeaderMap, name: axum::http::HeaderName) -> Option<&str> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}
fn random() -> SystemRandom {
    SystemRandom::new()
}
fn secret() -> String {
    let mut bytes = [0; 32];
    random()
        .fill(&mut bytes)
        .expect("System randomness unavailable");
    URL_SAFE_NO_PAD.encode(bytes)
}
fn unix_seconds() -> u64 {
    std::time::SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs()
}
pub(super) fn protected(value: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}
pub(super) fn error(status: StatusCode, detail: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"detail":detail})),
    )
        .into_response()
}
fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"error":"unauthenticated","reason":"missing_or_invalid","detail":"Unauthorized"}))).into_response()
}

pub(super) async fn me(access: Access) -> Response {
    protected(access.identity.value())
}

pub(super) async fn status(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let auth = &shared.auth;
    let audience = match auth.audience(shared.address, &headers, peer) {
        Ok(audience) => audience,
        Err(status) => return status.into_response(),
    };
    let mut providers = Vec::new();
    if auth.password.is_some() {
        providers.push("basic");
    }
    if auth.deployment_token.is_some() {
        providers.push("session-token");
    }
    let gated = audience == Audience::Remote;
    let mut flows = if gated && auth.password.is_some() {
        vec!["cookie", "native_pkce"]
    } else if gated {
        vec!["cookie"]
    } else {
        Vec::new()
    };
    if auth.oauth.configured() {
        flows.push("mercury_oauth");
        if gated {
            flows.push("desktop_handoff");
        }
        providers.push("google");
    }
    let mut status = json!({"version":env!("CARGO_PKG_VERSION"),"implementation":"mercury",
        "gateway_running":true,"gateway_state":"running","auth_required":gated,
        "auth_flows":flows,"auth_providers":providers,"peer_access":0});
    if auth.authorize(&shared.token, shared.address, &headers, peer)
        .is_ok_and(|access| access.member().is_none())
    {
        let root = shared.library.root().to_owned();
        if let Ok(Ok(id)) = tokio::task::spawn_blocking(move || upload::install_id(&root)).await {
            status["install_id"] = json!(id);
        }
    }
    if audience == Audience::Local && private_owner(&shared, &headers) {
        status["oauth_owner_enrolled"] = json!(auth.oauth.enrolled());
    }
    protected(status)
}

impl Auth {
    // Access came from authorize(). With no header credential, only a live
    // browser session can authenticate on the published remote authority.
    fn inbox_owner_scope(&self, access: &Access, headers: &HeaderMap, profile: &str) -> Option<String> {
        let published = self.published.as_ref()?;
        if access.audience != Audience::Remote || credential_count(headers) != 0
            || !published.matches_host(&request_host(headers).ok()?)
            || access.member().is_some() || access.inactive()
            || !self.is_oauth_owner(access.verified_identity()?.identity())
        {
            return None;
        }
        // Bind the form to its profile and owner without embedding a local path.
        let scope = json!([profile, access.run_scope()]);
        Some(blake3::hash(scope.to_string().as_bytes()).to_hex().to_string())
    }

    pub(super) fn permits_inbox_creation(
        &self, access: &Access, headers: &HeaderMap, profile: &str, scope: &str,
    ) -> bool {
        self.published.as_ref().is_some_and(|p| one_header(headers, header::ORIGIN) == Some(p.origin.as_str()))
            && self.inbox_owner_scope(access, headers, profile).as_deref() == Some(scope)
    }
}

pub(super) async fn landing(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let auth = &shared.auth;
    let published = match auth.publication(shared.address, &headers, peer) {
        Ok(published) => published,
        Err(response) => return response,
    };
    match auth.authorize(&shared.token, shared.address, &headers, peer) {
        Ok(access) => {
            let nonce = secret();
            let scope = auth.inbox_owner_scope(&access, &headers, &shared.profile_id).unwrap_or_default();
            let html = include_str!("auth/workspace.html").replace("__NONCE__", &nonce)
                .replace("__INBOX_SCOPE__", &scope);
            ([(header::CACHE_CONTROL, "no-store"),
                (header::REFERRER_POLICY, "no-referrer"),
                (header::CONTENT_SECURITY_POLICY, &format!("default-src 'none'; connect-src 'self'; style-src 'nonce-{nonce}'; script-src 'nonce-{nonce}'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"))],
                Html(html)).into_response()
        }
        Err(_) if auth.password.is_some() || auth.oauth.configured() => {
            Redirect::to(&format!("{}/login", published.prefix)).into_response()
        }
        Err(response) => response,
    }
}

pub(super) async fn providers(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = shared.auth.audience(shared.address, &headers, peer) {
        return status.into_response();
    }
    let mut providers = Vec::new();
    if shared.auth.password.is_some() {
        providers.push(
            json!({"name":"basic","display_name":"Username / Password","supports_password":true}),
        );
    }
    if shared.auth.oauth.configured() {
        providers.push(json!({"name":"google","display_name":"Google via Mercury Desktop","supports_password":false}));
    }
    if providers.is_empty() && shared.auth.deployment_token.is_none() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no auth providers registered",
        );
    }
    protected(json!({"providers":providers}))
}

fn cookie(response: &mut Response, published: &Published, key: &str, value: &str, age: u64) {
    let path = if published.prefix.is_empty() {
        "/"
    } else {
        &published.prefix
    };
    let value =
        format!("{key}={value}; Path={path}; Max-Age={age}; Secure; HttpOnly; SameSite=Lax");
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&value).expect("valid cookie"),
    );
}

fn login_form(password: bool, desktop: bool) -> Response {
    let nonce = secret();
    let password_form = if password {
        r#"<form id="login"><label>Username <input name="username" autocomplete="username" required></label>
<label>Password <input name="password" type="password" autocomplete="current-password" required></label>
<button>Sign in</button><p role="alert" id="error"></p></form>"#
    } else {
        ""
    };
    let desktop_form = if desktop {
        r#"<section id="desktop">
<a id="open-desktop" hidden>Open Mercury Desktop</a>
<p id="desktop-status" role="status">Preparing Desktop sign-in…</p>
<button id="retry-desktop" type="button" hidden>Start a new Desktop sign-in</button>
</section>"#
    } else {
        ""
    };
    let html = format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8">
<title>Sign in to Mercury</title><h1>Sign in to Mercury</h1>
{desktop_form}{password_form}
<script nonce="{nonce}">
const form = document.getElementById('login');
form?.addEventListener('submit', async event => {{
  event.preventDefault();
  const data = Object.fromEntries(new FormData(form));
  data.provider = 'basic';
  data.next = new URLSearchParams(location.search).get('next') || '';
  const output = document.getElementById('error');
  try {{
    const res = await fetch('auth/password-login', {{method:'POST', headers:{{'Content-Type':'application/json'}},
      body:JSON.stringify(data)}});
    const result = await res.json();
    if (!res.ok) throw new Error(result.detail || 'Sign-in failed');
    location.assign(result.next);
  }} catch (error) {{ output.textContent = error.message; }}
}});
const desktop = document.getElementById('desktop');
if (desktop) {{
  const link = document.getElementById('open-desktop');
  const status = document.getElementById('desktop-status');
  const retry = document.getElementById('retry-desktop');
  const requestJson = (path, data) => fetch('auth/mercury/handoff/' + path, {{
    method: 'POST', headers: {{'Content-Type':'application/json'}}, body: JSON.stringify(data)
  }});
  async function start() {{
    retry.hidden = true;
    link.hidden = true;
    status.textContent = 'Preparing Desktop sign-in…';
    try {{
      const response = await requestJson('start', {{}});
      if (!response.ok) throw new Error('Could not start Desktop sign-in.');
      const {{request, gateway}} = await response.json();
      const launch = new URL('mercury://gateway-sign-in');
      launch.searchParams.set('gateway', gateway);
      launch.searchParams.set('request', request);
      link.href = launch.href;
      link.hidden = false;
      status.textContent = 'Compare this code with the one shown in Desktop before approving: ' + request.slice(0, 8);
      const deadline = Date.now() + 300000;
      while (Date.now() < deadline) {{
        await new Promise(resolve => setTimeout(resolve, 2000));
        const redemption = await requestJson('redeem', {{request}});
        if (redemption.status === 202) continue;
        if (!redemption.ok) throw new Error('Desktop sign-in expired or was denied.');
        location.assign((await redemption.json()).next);
        return;
      }}
      throw new Error('Desktop sign-in expired.');
    }} catch (error) {{
      status.textContent = error.message;
      link.hidden = true;
      retry.hidden = false;
    }}
  }}
  retry.addEventListener('click', start);
  start();
}}
</script></html>"#
    );
    ([(header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_SECURITY_POLICY, &format!("default-src 'none'; connect-src 'self'; script-src 'nonce-{nonce}'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"))],
        Html(html)).into_response()
}

pub(super) async fn login(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = shared.auth.publication(shared.address, &headers, peer) {
        return response;
    }
    let password = shared.auth.password.is_some();
    let desktop = shared.auth.oauth.configured();
    if !password && !desktop {
        return error(StatusCode::NOT_FOUND, "No interactive sign-in provider");
    }
    login_form(password, desktop)
}

#[derive(Deserialize)]
pub(super) struct NativeAuthorize {
    provider: Option<String>,
    redirect_uri: String,
    state: String,
    code_challenge: String,
    code_challenge_method: String,
}

fn pkce_text(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

fn loopback_redirect(raw: &str) -> Option<reqwest::Url> {
    let uri = reqwest::Url::parse(raw).ok()?;
    let loopback = uri.host_str().is_some_and(|host| {
        host.trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    });
    (raw.len() <= 2048
        && loopback
        && uri.scheme() == "http"
        && uri.port().is_some()
        && uri.username().is_empty()
        && uri.password().is_none()
        && uri.fragment().is_none()
        && !uri
            .query_pairs()
            .any(|(k, _)| matches!(&*k, "code" | "state")))
    .then_some(uri)
}

pub(super) async fn native_authorize(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<NativeAuthorize>,
) -> Response {
    let auth = &shared.auth;
    let published = match auth.publication(shared.address, &headers, peer) {
        Ok(published) => published,
        Err(response) => return response,
    };
    if auth.password.is_none()
        || query
            .provider
            .as_deref()
            .is_some_and(|s| !s.is_empty() && s != "basic")
    {
        return error(StatusCode::NOT_FOUND, "Unknown provider");
    }
    let Some(redirect) = loopback_redirect(&query.redirect_uri) else {
        return error(StatusCode::BAD_REQUEST, "Invalid native redirect_uri");
    };
    if query.code_challenge_method != "S256"
        || !pkce_text(&query.code_challenge)
        || query.state.is_empty()
        || query.state.len() > 512
    {
        return error(
            StatusCode::BAD_REQUEST,
            "Invalid native authorization parameters",
        );
    }
    let handle = secret();
    let mut sign_ins = lock(&auth.sign_ins);
    sign_ins.prune();
    if sign_ins.pending.len() >= 64 {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pending native authorizations",
        );
    }
    sign_ins.pending.insert(
        handle.clone(),
        NativeRequest {
            challenge: query.code_challenge,
            redirect,
            state: query.state,
            expires: Instant::now() + Duration::from_secs(600),
        },
    );
    let mut response = Redirect::to(&format!("{}/login", published.prefix)).into_response();
    cookie(
        &mut response,
        published,
        &format!("{}_pkce", auth.cookie),
        &handle,
        600,
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
pub(super) struct PasswordLogin {
    provider: String,
    username: String,
    password: String,
    #[serde(default)]
    next: String,
}

fn login_target(prefix: &str, next: &str) -> String {
    let safe = next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && !next.bytes().any(|b| b.is_ascii_control())
        && !["%2f", "%5c", "%0d", "%0a"]
            .iter()
            .any(|s| next.to_ascii_lowercase().contains(s));
    if !safe {
        return format!("{prefix}/");
    }
    if next == prefix
        || next
            .strip_prefix(prefix)
            .is_some_and(|s| s.starts_with('/'))
    {
        return next.into();
    }
    format!("{prefix}{next}")
}

pub(super) async fn password_login(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<PasswordLogin>,
) -> Response {
    let auth = &shared.auth;
    let published = match auth.publication(shared.address, &headers, peer) {
        Ok(published) => published,
        Err(response) => return response,
    };
    let Some(password) = auth.password.clone().filter(|_| body.provider == "basic") else {
        return error(StatusCode::NOT_FOUND, "Unknown provider");
    };
    if body.username.len() > 512 || body.password.len() > 4096 {
        return error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    }
    {
        let mut sign_ins = lock(&auth.sign_ins);
        sign_ins
            .attempts
            .retain(|t| t.elapsed() < LOGIN_ATTEMPT_WINDOW);
        // The actual peer is the local proxy. A forwarded address cannot bypass this limit.
        if sign_ins.attempts.len() >= LOGIN_ATTEMPT_LIMIT {
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many login attempts. Try again shortly.",
            );
        }
        sign_ins.attempts.push_back(Instant::now());
    }
    let verified = {
        let password = password.clone();
        tokio::task::spawn_blocking(move || password.verify(&body.username, &body.password)).await
    };
    if !matches!(verified, Ok(true)) {
        return error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    }
    // A proven password clears the guess window, so bogus attempts cannot
    // lock the operator out (mirrors the deployment-token path).
    lock(&auth.sign_ins).attempts.clear();
    let challenge_cookie = format!("{}_pkce", auth.cookie);
    let mut sign_ins = lock(&auth.sign_ins);
    sign_ins.prune();
    if let Some(handle) = auth.read_cookie(&headers, &challenge_cookie) {
        let Some(mut pending) = sign_ins.pending.remove(handle) else {
            return error(
                StatusCode::BAD_REQUEST,
                "Native login expired or unknown; restart sign-in.",
            );
        };
        if sign_ins.codes.len() >= 256 {
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pending native login codes",
            );
        }
        let code = secret();
        pending
            .redirect
            .query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &pending.state);
        sign_ins.codes.insert(
            code,
            Code {
                challenge: pending.challenge,
                expires: Instant::now() + Duration::from_secs(120),
            },
        );
        let mut response = protected(json!({"ok":true,"next":pending.redirect.as_str()}));
        cookie(&mut response, published, &challenge_cookie, "", 0);
        return response;
    }
    if sign_ins.browser.len() >= 256 {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many sign-ins");
    }
    let token = new_browser_session(
        auth,
        &mut sign_ins,
        &headers,
        password_identity(&password),
        password.ttl,
    );
    let mut response =
        protected(json!({"ok":true,"next":login_target(&published.prefix, &body.next)}));
    cookie(
        &mut response,
        published,
        &auth.cookie,
        &token,
        password.ttl.as_secs(),
    );
    response
}

fn password_identity(password: &Password) -> Identity {
    Identity {
        provider: "basic",
        user: password.username.clone(),
        label: password.username.clone(),
        expires_at: 0,
        verified: None,
        member: None,
    }
}

fn new_session(
    mut identity: Identity,
    audience: Audience,
    ttl: Duration,
    revoked: CancellationToken,
) -> LoginSession {
    identity.expires_at = unix_seconds() + ttl.as_secs();
    LoginSession {
        identity,
        expires: Instant::now() + ttl,
        revoked,
        audience,
    }
}

fn new_browser_session(
    auth: &Auth,
    sign_ins: &mut SignIns,
    headers: &HeaderMap,
    identity: Identity,
    ttl: Duration,
) -> String {
    if let Some(previous) = auth.read_cookie(headers, &auth.cookie)
        && let Some(session) = sign_ins.browser.remove(previous)
    {
        session.revoked.cancel();
    }
    let token = secret();
    sign_ins.browser.insert(
        token.clone(),
        new_session(identity, Audience::Remote, ttl, CancellationToken::new()),
    );
    token
}

#[derive(Deserialize)]
pub(super) struct NativeToken {
    code: String,
    code_verifier: String,
}

fn native_tokens(
    sign_ins: &mut SignIns,
    identity: Identity,
    audience: Audience,
    ttl: Duration,
    revoked: CancellationToken,
) -> Response {
    if sign_ins.native.len() >= 512 || sign_ins.refresh.len() >= 256 {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many sign-ins");
    }
    let access = secret();
    let refresh = secret();
    let session = new_session(identity, audience, ttl, revoked.clone());
    let identity = session.identity.clone();
    let mut tokens = json!({"access_token":access,"refresh_token":refresh,"token_type":"Bearer",
        "expires_at":identity.expires_at,"provider":identity.provider,"user_id":identity.user});
    if let Some(verified) = &identity.verified {
        tokens["issuer"] = json!(verified.identity().issuer);
        tokens["subject"] = json!(verified.identity().subject);
    }
    if let Some(member) = identity.member {
        tokens["member_id"] = json!(member.member());
        tokens["policy_profile_id"] = json!(member.profile());
    }
    sign_ins.native.insert(access.clone(), session);
    sign_ins.refresh.insert(
        refresh,
        RefreshGrant {
            expires: Instant::now() + Duration::from_secs(30 * 86_400),
            access,
            identity,
            audience,
            revoked,
            session_ttl: ttl,
        },
    );
    protected(tokens)
}

pub(super) async fn native_token(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<NativeToken>,
) -> Response {
    let auth = &shared.auth;
    if let Err(response) = auth.publication(shared.address, &headers, peer) {
        return response;
    }
    let Some(password) = auth.password.as_ref() else {
        return error(StatusCode::NOT_FOUND, "Unknown provider");
    };
    let mut sign_ins = lock(&auth.sign_ins);
    sign_ins.prune();
    let Some(code) = sign_ins.codes.remove(&body.code) else {
        return error(
            StatusCode::BAD_REQUEST,
            "Native login expired or unknown; restart sign-in.",
        );
    };
    let digest = digest::digest(&digest::SHA256, body.code_verifier.as_bytes());
    if !pkce_text(&body.code_verifier)
        || !same_secret(&code.challenge, &URL_SAFE_NO_PAD.encode(digest))
    {
        return error(StatusCode::BAD_REQUEST, "Invalid native login code");
    }
    native_tokens(
        &mut sign_ins,
        password_identity(password),
        Audience::Remote,
        password.ttl,
        CancellationToken::new(),
    )
}

#[derive(Deserialize)]
pub(super) struct Refresh {
    refresh_token: String,
}

pub(super) async fn native_refresh(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Refresh>,
) -> Response {
    let auth = &shared.auth;
    let audience = match auth.audience(shared.address, &headers, peer) {
        Ok(audience) => audience,
        Err(status) => return status.into_response(),
    };
    if !auth.oauth.configured() {
        if let Err(response) = auth.publication(shared.address, &headers, peer) {
            return response;
        }
        if auth.password.is_none() {
            return error(StatusCode::NOT_FOUND, "Unknown provider");
        }
    }
    let mut sign_ins = lock(&auth.sign_ins);
    sign_ins.prune();
    if body.refresh_token.is_empty() {
        return error(StatusCode::BAD_REQUEST, "refresh_token required");
    }
    // Removing the grant and the access token it issued frees the room its
    // replacement needs, so a full table cannot consume a valid refresh token.
    let Some(grant) = sign_ins
        .refresh
        .get(&body.refresh_token)
        .filter(|grant| grant.audience == audience && !grant.revoked.is_cancelled())
    else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(
                json!({"error":"session_expired","reason":"invalid_refresh_token",
                "detail":"Refresh token expired or invalid; start a new sign-in."}),
            ),
        )
            .into_response();
    };
    if let Err(response) = auth.require_session(&grant.identity) {
        return response;
    }
    let grant = sign_ins.refresh.remove(&body.refresh_token).unwrap();
    // Connections already open remain live and share the family's revocation.
    sign_ins.native.remove(&grant.access);
    native_tokens(
        &mut sign_ins,
        grant.identity,
        audience,
        grant.session_ttl,
        grant.revoked,
    )
}

pub(super) async fn logout(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let auth = &shared.auth;
    let published = match auth.publication(shared.address, &headers, peer) {
        Ok(published) => published,
        Err(response) => return response,
    };
    let mut sign_ins = lock(&auth.sign_ins);
    if let Some(token) = auth.read_cookie(&headers, &auth.cookie)
        && let Some(session) = sign_ins.browser.remove(token)
    {
        session.revoked.cancel();
    }
    let pkce = format!("{}_pkce", auth.cookie);
    if let Some(token) = auth.read_cookie(&headers, &pkce) {
        sign_ins.pending.remove(token);
    }
    let mut response = Redirect::to(&format!("{}/login", published.prefix)).into_response();
    cookie(&mut response, published, &auth.cookie, "", 0);
    cookie(&mut response, published, &pkce, "", 0);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

impl Access {
    pub(super) fn run_scope(&self) -> String {
        let scope = json!([self.identity.provider, self.identity.user, self.effect_actor()]);
        blake3::hash(scope.to_string().as_bytes()).to_hex().to_string()
    }

    /// An HTTP event stream can outlive the credential that opened it.
    pub(super) fn inactive(&self) -> bool {
        self.expires.is_some_and(|until| until <= Instant::now())
            || self.revoked.as_ref().is_some_and(|token| token.is_cancelled())
    }
}

pub(super) struct Ticket {
    issued: Instant,
    audience: Audience,
    local_native: bool,
    provider_admin: bool,
    principal: Option<Principal>,
    revoked: Option<CancellationToken>,
    expires: Option<Instant>,
    verified: Option<mercury::VerifiedLogin>,
    member: Option<PolicyActor>,
}

#[derive(Default)]
pub(super) struct Tickets {
    sockets: StdMutex<HashMap<String, Ticket>>,
    jobs: StdMutex<HashMap<String, (String, Instant)>>,
}
impl Tickets {
    #[cfg(test)]
    pub(super) fn issue_native(&self) -> Option<String> {
        self.issue(Audience::Local, true, true, None, None, None, None, None)
    }

    pub(super) fn issue_owner(&self, profile: &str) -> Option<String> {
        let principal = Principal::full(profile.to_owned(), "owner".into());
        self.issue(Audience::Local, true, true, None, None, None, None, Some(principal))
    }

    pub(super) fn issue_scoped(&self, principal: Principal) -> Option<String> {
        self.issue(Audience::Local, false, false, None, None, None, None, Some(principal))
    }

    fn issue(
        &self,
        audience: Audience,
        local_native: bool,
        provider_admin: bool,
        revoked: Option<CancellationToken>,
        expires: Option<Instant>,
        verified: Option<mercury::VerifiedLogin>,
        member: Option<PolicyActor>,
        principal: Option<Principal>,
    ) -> Option<String> {
        self.store(Ticket {
            issued: Instant::now(),
            audience,
            local_native,
            provider_admin,
            principal,
            revoked,
            expires,
            verified,
            member,
        })
    }

    /// Private socket grants for job changes are separate from WebSocket
    /// tickets. Neither kind can be used in place of the other.
    pub(super) fn issue_job(&self, profile: &str) -> Option<String> {
        let mut jobs = lock(&self.jobs);
        jobs.retain(|_, (_, issued)| issued.elapsed() < TICKET_TTL);
        if jobs.len() >= 256 {
            return None;
        }
        let token = secret();
        jobs.insert(token.clone(), (profile.to_owned(), Instant::now()));
        Some(token)
    }

    pub(super) fn redeem_job(&self, token: &str, profile: &str) -> bool {
        let mut jobs = lock(&self.jobs);
        if !jobs.get(token).is_some_and(|(owner, issued)| owner == profile && issued.elapsed() < TICKET_TTL) {
            return false;
        }
        jobs.remove(token);
        true
    }

    fn store(&self, ticket: Ticket) -> Option<String> {
        let mut tickets = lock(&self.sockets);
        tickets.retain(|_, ticket| ticket.valid());
        if tickets.len() >= 256 {
            return None;
        }
        let id = secret();
        tickets.insert(id.clone(), ticket);
        Some(id)
    }

    pub(super) fn redeem(&self, token: &str, audience: Audience, profile: &str, scoped_native: bool) -> Option<Ticket> {
        let mut tickets = lock(&self.sockets);
        let ticket = tickets.get(token)?;
        if ticket.audience != audience || !ticket.valid() {
            return None;
        }
        match &ticket.principal {
            Some(principal) if principal.profile == profile && (principal.grant.is_none() || scoped_native) => {},
            // Only old in-process fixtures issue a ticket without a principal.
            None if cfg!(test) => {},
            _ => return None,
        }
        tickets.remove(token)
    }

    pub(super) fn mint(&self, access: Access, profile: &str) -> Response {
        match self.store(Ticket::from_access(access, profile)) {
            Some(ticket) => protected(json!({"ticket":ticket,"ttl_seconds":TICKET_TTL.as_secs()})),
            None => StatusCode::TOO_MANY_REQUESTS.into_response(),
        }
    }
}

impl Ticket {
    pub(super) fn from_access(access: Access, profile: &str) -> Self {
        let actor = format!("{}:{}", access.identity.provider, access.identity.user);
        Self {
            issued: Instant::now(),
            audience: access.audience,
            local_native: false,
            provider_admin: access.provider_admin(),
            principal: Some(Principal::full(profile.to_owned(), actor)),
            revoked: access.revoked,
            expires: access.expires,
            verified: access.identity.verified,
            member: access.identity.member,
        }
    }

    fn valid(&self) -> bool {
        self.issued.elapsed() < TICKET_TTL
            && self.expires.is_none_or(|until| until > Instant::now())
            && self
                .revoked
                .as_ref()
                .is_none_or(|token| !token.is_cancelled())
    }

    pub(super) fn principal(&self) -> Option<Principal> { self.principal.clone() }

    pub(super) fn local_native(&self) -> bool {
        self.local_native
    }

    pub(super) fn provider_admin(&self) -> bool {
        self.provider_admin
    }

    pub(super) fn verified_identity(&self) -> Option<&mercury::VerifiedLogin> {
        self.verified.as_ref()
    }

    pub(super) fn member(&self) -> Option<PolicyActor> {
        self.member
    }

    pub(super) fn watch_session(&self) -> (CancellationToken, tokio_util::sync::DropGuard) {
        let cancelled = self
            .revoked
            .as_ref()
            .map(CancellationToken::child_token)
            .unwrap_or_default();
        if let Some(expires) = self.expires {
            let connection = cancelled.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = connection.cancelled() => {}
                    _ = tokio::time::sleep_until(expires.into()) => connection.cancel(),
                }
            });
        }
        let finished = cancelled.clone().drop_guard();
        (cancelled, finished)
    }
}

#[cfg(test)]
mod remote_tests;

#[cfg(test)]
mod scoped_ticket_tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn job_grants_are_bound_to_the_profile_and_cannot_open_a_socket() {
        let tickets = Tickets::default();
        let job = tickets.issue_job("first").unwrap();
        assert!(!tickets.redeem_job(&job, "other"));
        assert!(tickets.redeem(&job, Audience::Local, "first", true).is_none());
        assert!(tickets.redeem_job(&job, "first"));
        assert!(!tickets.redeem_job(&job, "first"));
        let session = tickets.issue_owner("first").unwrap();
        assert!(!tickets.redeem_job(&session, "first"));
        assert!(tickets.redeem(&session, Audience::Local, "first", false).is_some());
        let expired = tickets.issue_job("first").unwrap();
        lock(&tickets.jobs).get_mut(&expired).unwrap().1 -= TICKET_TTL;
        assert!(!tickets.redeem_job(&expired, "first"));
    }

    #[test]
    fn scoped_ticket_checks_context_before_consuming() {
        let tickets = Tickets::default();
        let grant = SessionGrant {
            actor: "fixture".into(),
            sessions: BTreeSet::from(["session-a".into()]),
            operations: BTreeSet::from([SessionOperation::Read]),
        };
        let id = tickets.issue_scoped(Principal::scoped("profile-a".into(), grant)).unwrap();
        assert!(tickets.redeem(&id, Audience::Remote, "profile-a", true).is_none());
        assert!(tickets.redeem(&id, Audience::Local, "profile-b", true).is_none());
        assert!(tickets.redeem(&id, Audience::Local, "profile-a", false).is_none());
        assert!(tickets.redeem(&id, Audience::Local, "profile-a", true).is_some());
        assert!(tickets.redeem(&id, Audience::Local, "profile-a", true).is_none());
    }
}
