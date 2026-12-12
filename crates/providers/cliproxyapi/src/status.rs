//! Operator-requested pool health and live quota. OAuth credentials stay in CLIProxyAPI.
use super::{
    catalog::{ReadError, entries, read, read_with_headers, request},
    group_label, key_digest,
    management::{self, KEY_REJECTED, MANAGEMENT_BYTES, OperatorGuard},
    provider_group,
    quota::{self, Adapter, Runner, Usage, iso as date},
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use mercury_engine::{
    Config,
    cliproxyapi::{root, url},
};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fmt::Write,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

const V8_LIST: &str = "/v8/management/credentials";
const V0_LIST: &str = "/v0/management/auth-files";
const V8_LATEST: &str = "/v8/management/server/latest-version";
const V0_LATEST: &str = "/v0/management/latest-version";
const MAX_ACCOUNTS: usize = 20;
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const QUOTA_BUDGET: Duration = Duration::from_secs(60);
const LISTING_TTL: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct Account {
    provider: String,
    label: String,
    base_state: &'static str,
    until: Option<DateTime<Utc>>,
    renewal: Option<Renewal>,
    cooldown_reason: Option<String>,
    diagnostic: Option<String>,
    model_cooldowns: Vec<DateTime<Utc>>,
    priority: Option<i64>,
    recent: (u64, u64),
    total: (u64, u64),
    usage: Usage,
    quota_supported: bool,
    plugin: bool,
    live: Option<Live>,
}

#[derive(Clone, Copy)]
enum Renewal {
    Valid(Option<DateTime<Utc>>),
    Expired,
    Required,
}

impl Renewal {
    fn effective(self, now: DateTime<Utc>) -> Self {
        match self {
            Self::Valid(Some(expires)) if expires <= now => Self::Expired,
            renewal => renewal,
        }
    }
}

#[derive(Clone, Copy)]
enum Live {
    Checked,
    Failed(&'static str),
    Deferred(&'static str),
}

#[derive(PartialEq, PartialOrd)]
enum Availability {
    Room(Vec<f64>),
    Out {
        unknown: bool,
        reset: Option<DateTime<Utc>>,
    },
    Failed,
    Deferred,
}

impl Account {
    fn state(&self, now: DateTime<Utc>) -> &'static str {
        if self.base_state == "disabled" {
            return "disabled";
        }
        if self.renewal.is_some_and(|renewal| {
            matches!(renewal.effective(now), Renewal::Expired | Renewal::Required)
        }) {
            return "error";
        }
        if self.until.is_some_and(|until| until > now) {
            return "cooling";
        }
        if self.base_state == "active" && self.usage.exhausted(now) {
            return "limited";
        }
        self.base_state
    }

    fn availability(&self, now: DateTime<Utc>) -> Availability {
        match self.live {
            Some(Live::Checked) => match self.usage.out_until(now) {
                Some(reset) => Availability::Out {
                    unknown: reset.is_none(),
                    reset,
                },
                None => Availability::Room(self.usage.fullness(now)),
            },
            Some(Live::Failed(_)) => Availability::Failed,
            _ => Availability::Deferred,
        }
    }
}

#[derive(Clone)]
struct View {
    version: Option<Version>,
    accounts: Vec<Account>,
    timed_out: bool,
    at: Instant,
}

#[derive(Clone, PartialEq, Eq)]
struct Pool {
    endpoint: Url,
    credential: [u8; 32],
}

#[derive(PartialEq, Eq)]
struct Key {
    pool: Pool,
    selector: Option<String>,
}

struct Listing {
    version: Option<Version>,
    accounts: Vec<(Account, Option<quota::Target>)>,
    at: Instant,
}

impl Listing {
    fn view(&self) -> View {
        View {
            version: self.version.clone(),
            accounts: self
                .accounts
                .iter()
                .map(|(account, _)| account.clone())
                .collect(),
            timed_out: false,
            at: self.at,
        }
    }
}

static LISTINGS: LazyLock<Mutex<VecDeque<(Pool, Arc<Listing>)>>> = LazyLock::new(Default::default);
static VIEWS: LazyLock<Mutex<VecDeque<(Key, View)>>> = LazyLock::new(Default::default);
static LATEST: tokio::sync::Mutex<Option<(Instant, Option<Version>)>> =
    tokio::sync::Mutex::const_new(None);

#[derive(Clone)]
struct Version {
    display: String,
    order: [u32; 3],
}

impl Version {
    fn parse(value: &str) -> Option<Self> {
        let (core, suffix) = value
            .split_once(['-', '+'])
            .map_or((value, None), |(core, suffix)| (core, Some(suffix)));
        if suffix.is_some_and(|suffix| {
            !(1..=24).contains(&suffix.len())
                || !suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        }) {
            return None;
        }
        let core = core.strip_prefix('v').unwrap_or(core);
        let mut order = [0; 3];
        let mut count = 0;
        for (index, part) in core.split('.').enumerate() {
            let max_digits = if index == 0 { 4 } else { 6 };
            if index >= 4
                || part.is_empty()
                || part.len() > max_digits
                || !part.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            if let Some(number) = order.get_mut(index) {
                *number = part.parse().ok()?;
            }
            count += 1;
        }
        (count >= 2).then(|| Self {
            display: value.to_owned(),
            order,
        })
    }
}

enum FetchError {
    Request(ReadError),
    MissingApiCall,
}

impl From<ReadError> for FetchError {
    fn from(error: ReadError) -> Self {
        Self::Request(error)
    }
}

/// Fetch health or quota for the selected group on a configured proxy.
pub(super) async fn report(
    config: &Config,
    client: &Client,
    group: Option<&str>,
    detail: bool,
    live: bool,
) -> Result<String> {
    let endpoint = root(&config.base_url)?;
    let key = config
        .cliproxyapi
        .as_ref()
        .map(|settings| settings.management_api_key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .context("Public-only CLIProxyAPI endpoint. Add a management key in Provider settings to view account status.")?;
    let lookup = Key {
        pool: Pool {
            endpoint,
            credential: key_digest(&key),
        },
        selector: group.map(str::to_owned),
    };
    let cached_view = || {
        if live {
            cached_quota(&lookup)
        } else {
            cached_listing(&lookup.pool).map(|listing| listing.view())
        }
    };
    let overview = !detail && !live && group.is_none();
    let prior = cached_view();
    if let Some(view) = &prior {
        // Catalog discovery or another Mercury process can reject a key while this view is warm.
        let (root, key) = (lookup.pool.endpoint.clone(), key.clone());
        if tokio::task::spawn_blocking(move || management::rejected(&root, &key)).await? {
            forget_views(&lookup);
            anyhow::bail!("{KEY_REJECTED}");
        }
        if !overview || view.version.is_none() {
            return Ok(render(view, group, detail, live, true, None));
        }
        if let Ok(latest) = LATEST.try_lock()
            && let Some(version) = cached_version(&latest)
        {
            return Ok(render(view, group, detail, live, true, version));
        }
    }
    let guard = OperatorGuard::acquire(lookup.pool.endpoint.clone(), key.clone()).await?;
    // An authenticated listing proves the management credential before any other request.
    let cached_view = cached_view();
    let from_cache = cached_view.is_some();
    let result = match cached_view {
        Some(view) => Ok(view),
        None => {
            let secrets: Vec<_> = config.credential_values().collect();
            fetch(client, &lookup.pool, &key, group, live, &secrets).await
        }
    };
    let view = match result {
        Ok(view) => view,
        Err(FetchError::Request(ReadError::Http(StatusCode::UNAUTHORIZED))) => {
            guard.reject().await;
            forget_views(&lookup);
            anyhow::bail!("CLIProxyAPI rejected the management key");
        }
        Err(FetchError::Request(ReadError::Http(StatusCode::FORBIDDEN))) => {
            anyhow::bail!("CLIProxyAPI management access is forbidden or disabled");
        }
        Err(FetchError::Request(ReadError::Http(StatusCode::NOT_FOUND))) => {
            anyhow::bail!("This CLIProxyAPI endpoint does not provide an account listing");
        }
        Err(FetchError::Request(ReadError::Http(status))) => {
            anyhow::bail!("CLIProxyAPI management is unavailable (HTTP {status})");
        }
        Err(FetchError::Request(ReadError::Payload)) => {
            anyhow::bail!("Could not read account status from CLIProxyAPI");
        }
        Err(FetchError::MissingApiCall) => {
            anyhow::bail!("{}", quota::Failure::MissingApiCall.message());
        }
    };
    let latest = if overview && view.version.is_some() {
        match latest_version(client, &lookup.pool.endpoint, &key).await {
            Ok(version) => version,
            Err(()) => {
                guard.reject().await;
                forget_views(&lookup);
                return Ok(render(&view, group, detail, live, from_cache, None));
            }
        }
    } else {
        None
    };
    let text = render(&view, group, detail, live, from_cache, latest.as_ref());
    if live && !view.timed_out {
        let mut views = VIEWS.lock().expect("status cache");
        views.retain(|(key, _)| key != &lookup);
        views.push_front((lookup, view));
        views.truncate(32);
    }
    Ok(text)
}

fn forget_views(key: &Key) {
    VIEWS
        .lock()
        .expect("status cache")
        .retain(|(item, _)| item.pool != key.pool);
    LISTINGS
        .lock()
        .expect("account listing cache")
        .retain(|(pool, _)| pool != &key.pool);
}

// The outer Option distinguishes a fresh failed check from an expired cache entry.
fn cached_version(cache: &Option<(Instant, Option<Version>)>) -> Option<Option<&Version>> {
    let (at, version) = cache.as_ref()?;
    let ttl = Duration::from_secs(if version.is_some() { 6 * 3600 } else { 600 });
    (at.elapsed() < ttl).then_some(version.as_ref())
}

async fn latest_version(client: &Client, root: &Url, key: &str) -> Result<Option<Version>, ()> {
    let mut cache = LATEST.lock().await;
    if let Some(version) = cached_version(&cache) {
        return Ok(version.cloned());
    }
    let query = |path| {
        read::<Value>(
            request(client, url(root, path), key).timeout(Duration::from_secs(3)),
            4096,
        )
    };
    let response = match query(V8_LATEST).await {
        Err(ReadError::Http(StatusCode::NOT_FOUND)) => query(V0_LATEST).await,
        response => response,
    };
    let version = match response {
        Ok(body) => body["latest-version"].as_str().and_then(Version::parse),
        Err(ReadError::Http(StatusCode::UNAUTHORIZED)) => {
            *cache = Some((Instant::now(), None));
            return Err(());
        }
        Err(_) => None,
    };
    *cache = Some((Instant::now(), version.clone()));
    Ok(version)
}

fn cached_quota(key: &Key) -> Option<View> {
    let views = VIEWS.lock().expect("status cache");
    views
        .iter()
        .find(|(other, view)| other == key && view.at.elapsed() < QUOTA_BUDGET)
        .map(|(_, view)| view.clone())
}

fn cached_listing(pool: &Pool) -> Option<Arc<Listing>> {
    let mut listings = LISTINGS.lock().expect("account listing cache");
    listings.retain(|(_, listing)| listing.at.elapsed() < LISTING_TTL);
    listings
        .iter()
        .find(|(other, _)| other == pool)
        .map(|(_, listing)| listing.clone())
}

async fn fetch_listing(
    client: &Client,
    pool: &Pool,
    key: &str,
    secrets: &[&str],
) -> Result<Arc<Listing>, ReadError> {
    if let Some(listing) = cached_listing(pool) {
        return Ok(listing);
    }
    let root = &pool.endpoint;
    let listing = |path| request(client, url(root, path), key).timeout(LIST_TIMEOUT);
    let (body, headers) = match read_with_headers::<Value>(listing(V8_LIST), MANAGEMENT_BYTES).await
    {
        Err(ReadError::Http(StatusCode::NOT_FOUND)) => {
            read_with_headers::<Value>(listing(V0_LIST), MANAGEMENT_BYTES).await?
        }
        result => result?,
    };
    if !body["files"].is_array() {
        return Err(ReadError::Payload);
    }
    let version = headers
        .get("x-cpa-version")
        .and_then(|value| value.to_str().ok())
        .and_then(Version::parse);
    let now = Utc::now();
    let mut accounts = Vec::new();
    for row in entries(&body, "files").filter(|row| row.is_object()) {
        let mut account = account(row, accounts.len() + 1, now, secrets);
        let target = Adapter::from_listing(&account.provider, row).and_then(|adapter| {
            account.quota_supported = true;
            account.plugin = adapter.plugin();
            adapter.target(row)
        });
        accounts.push((account, target));
    }
    let listing = Arc::new(Listing {
        version,
        accounts,
        at: Instant::now(),
    });
    let mut listings = LISTINGS.lock().expect("account listing cache");
    listings.push_front((pool.clone(), listing.clone()));
    listings.truncate(16);
    Ok(listing)
}

async fn fetch(
    client: &Client,
    pool: &Pool,
    key: &str,
    group: Option<&str>,
    live: bool,
    secrets: &[&str],
) -> Result<View, FetchError> {
    let listing = fetch_listing(client, pool, key, secrets).await?;
    let mut view = listing.view();
    if !live {
        return Ok(view);
    }
    // These CLIProxyAPI releases forwarded request bodies with the token placeholder intact.
    let devin_requires_upgrade = view.version.as_ref().is_some_and(|version| {
        matches!(
            version.display.as_str(),
            "7.3.0" | "v7.3.0" | "7.3.1" | "v7.3.1"
        )
    });
    let now = Utc::now();
    let mut targets = VecDeque::new();
    let mut seen = HashSet::new();
    for (index, (account, (_, target))) in
        view.accounts.iter_mut().zip(&listing.accounts).enumerate()
    {
        if !account.quota_supported || !account.matches(group) || account.state(now) == "disabled" {
            continue;
        }
        account.live = if devin_requires_upgrade && account.provider == "devin" {
            Some(Live::Deferred(
                "Devin live quota requires CLIProxyAPI v7.3.2 or newer",
            ))
        } else if targets.len() >= MAX_ACCOUNTS {
            Some(Live::Deferred("Quota check deferred"))
        } else if let Some(target) = target {
            if seen.insert(target.index.as_str()) {
                targets.push_back((index, target.clone()));
                None
            } else {
                Some(Live::Deferred("Duplicate account index"))
            }
        } else {
            Some(Live::Failed("CLIProxyAPI lists no account index"))
        };
    }
    if !targets.is_empty() {
        let runner = Runner::new(client, &pool.endpoint, key, QUOTA_BUDGET);
        // Prove management authorization serially before allowing concurrent accounts.
        while !runner.authenticated() {
            let Some((index, target)) = targets.pop_front() else {
                break;
            };
            let result = runner.probe(&target, now).await;
            apply_probe(&mut view.accounts[index], result)?;
        }
        let mut pending = stream::iter(targets)
            .map(|(index, target)| {
                let runner = &runner;
                async move { (index, runner.probe(&target, now).await) }
            })
            .buffer_unordered(4);
        while let Some((index, result)) = pending.next().await {
            apply_probe(&mut view.accounts[index], result)?;
        }
        view.timed_out = runner.expired();
    }
    view.at = Instant::now();
    Ok(view)
}

impl Account {
    fn matches(&self, group: Option<&str>) -> bool {
        group.is_none_or(|group| group == self.provider || group == "plugin" && self.plugin)
    }
}

fn apply_probe(
    account: &mut Account,
    result: Result<Usage, quota::Failure>,
) -> Result<(), FetchError> {
    match result {
        Ok(mut usage) => {
            usage.subscription_until = account.usage.subscription_until;
            account.usage = usage;
            account.live = Some(Live::Checked);
        }
        Err(quota::Failure::MissingApiCall) => return Err(FetchError::MissingApiCall),
        Err(error) => {
            if let Some(status) = error.auth_status() {
                return Err(ReadError::Http(status).into());
            }
            account.live = Some(match error {
                quota::Failure::Deferred => Live::Deferred(error.message()),
                _ => Live::Failed(error.message()),
            });
        }
    }
    Ok(())
}

fn protected(text: &str, secrets: &[&str]) -> bool {
    let lower = text.to_ascii_lowercase();
    secrets.iter().map(|secret| secret.trim()).any(|secret| {
        if secret.is_empty() || secret.len() > lower.len() {
            false
        } else if secret.len() < 4 {
            lower
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .any(|word| word.eq_ignore_ascii_case(secret))
        } else {
            lower.contains(&secret.to_ascii_lowercase())
        }
    })
}

fn masked_diagnostic(raw: &Value, secrets: &[&str]) -> Option<String> {
    let message = raw.as_str()?.trim();
    if message.is_empty()
        || message.len() > 256
        || !message.is_ascii()
        || message.bytes().any(|byte| byte.is_ascii_control())
    {
        return None;
    }
    let lower = message.to_ascii_lowercase();
    // Authentication fields and free-text network diagnostics can contain bare tokens
    // or hostnames. Show a category rather than guessing which word is sensitive.
    if [
        "authorization",
        "bearer ",
        "basic ",
        "password",
        "api_key",
        "api-key",
        "api key",
        "token=",
        "token:",
        "token ",
        "refresh_token",
        "access_token",
        "secret=",
        "secret:",
        "cookie",
        "lookup ",
        "dial ",
        "read tcp",
        "write tcp",
        "proxyconnect",
        "-----begin",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || secrets.iter().any(|secret| {
            secret.len() <= lower.len()
                && secret.contains(char::is_whitespace)
                && lower.contains(&secret.to_ascii_lowercase())
        })
    {
        return if lower.contains("access token expired")
            || lower.contains("access token has expired")
        {
            Some("Vendor access token expired".into())
        } else if lower.contains("subscription expired")
            || lower.contains("subscription has expired")
        {
            Some("Subscription expired. Renew the plan with the provider.".into())
        } else {
            None
        };
    }

    let mut text = String::new();
    let mut visible = false;
    for word in message.split_ascii_whitespace() {
        let core = word.trim_matches(['.', ',', ':', '!', '?', '(', ')', '\'', '"']);
        let safe = !core.is_empty()
            && core.len() <= 20
            && !word.contains("::")
            && !word.starts_with(['.', ':'])
            && core
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !(core.len() >= 12 && core.bytes().all(|byte| byte.is_ascii_hexdigit()))
            && !(core.len() > 3 && core.bytes().all(|byte| byte.is_ascii_digit()))
            && !core.eq_ignore_ascii_case("localhost")
            && !protected(core, secrets);
        let word = if safe { word } else { "…" };
        if !safe && text.ends_with('…') {
            continue;
        }
        if text.len() + word.len() + 1 > 80 {
            break;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(word);
        visible |= safe;
    }
    visible.then_some(text)
}

fn cooldown_reason(raw: &Value, secrets: &[&str]) -> Option<String> {
    Some(
        match raw.as_str()?.trim() {
            "" | "unknown" => return None,
            "quota" | "quota_exceeded" => "vendor limit reached",
            "credential_quota" => "vendor limit reached, all models",
            "cloudflare_challenge" => "Cloudflare challenge",
            "model_not_supported" => "model not supported",
            "invalid_grant" => "refresh token rejected",
            "payment_required" => "access refused or no credit",
            "transient_rate_limit" => "vendor rate limited",
            "unauthorized" => "token rejected by vendor",
            "not_found" => "vendor HTTP 404",
            "transient_error" => "temporary vendor error",
            _ => return masked_diagnostic(raw, secrets),
        }
        .into(),
    )
}

fn account(row: &Value, index: usize, now: DateTime<Utc>, secrets: &[&str]) -> Account {
    let mut secrets = secrets.to_vec();
    secrets.extend(
        [
            &row["auth_index"],
            &row["project_id"],
            &row["quota_plugin_id"],
            &row["id_token"]["chatgpt_account_id"],
            &row["access_token"],
            &row["refresh_token"],
        ]
        .into_iter()
        .filter_map(Value::as_str),
    );
    let provider = row["provider"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| row["type"].as_str())
        .filter(|value| {
            value.len() <= 128
                && !protected(value, &secrets)
                && (value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b' '))
                    || value.eq_ignore_ascii_case("kimi.ai")
                    || value.eq_ignore_ascii_case("kimi.com"))
        })
        .and_then(provider_group)
        .unwrap_or_else(|| "other".into());
    let name = row["label"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| row["name"].as_str())
        .unwrap_or_default();
    let short = name.strip_prefix(&format!("{provider}-")).unwrap_or(name);
    // Keep only a short hint to distinguish accounts within a provider.
    let hint: String = if short.len() > 256 || protected(short, &secrets) {
        String::new()
    } else {
        short
            .chars()
            .take(2)
            .filter(char::is_ascii_alphanumeric)
            .collect()
    };
    let label = if hint.len() == 2 {
        format!("{provider}-{hint}… #{index}")
    } else {
        format!("{provider} #{index}")
    };
    let mut usage = quota::recorded(&provider, row);
    usage.plan = usage.plan.filter(|plan| !protected(plan, &secrets));
    let cooldown = entries(row, "cooldowns")
        .filter(|item| item["scope"] == "credential")
        .filter_map(|item| Some((date(&item["retry_at"])?, &item["reason"])))
        .filter(|(time, _)| *time > now)
        .max_by_key(|(time, _)| *time);
    let (until, cooldown_reason) = match cooldown {
        Some((time, reason)) => (Some(time), cooldown_reason(reason, &secrets)),
        None => (
            date(&row["next_retry_after"]).filter(|time| *time > now),
            None,
        ),
    };
    let model_cooldowns = entries(row, "cooldowns")
        .filter(|item| item["scope"] == "model")
        .filter_map(|item| date(&item["retry_at"]))
        .filter(|time| *time > now)
        .collect();
    let status = row["status"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let base_state = if row["disabled"] == true || status == "disabled" {
        "disabled"
    } else if row["unavailable"] == true || status == "error" {
        "error"
    } else {
        match status.as_str() {
            "active" => "active",
            "pending" => "pending",
            "refreshing" => "refreshing",
            _ => "unknown",
        }
    };
    let renewal = (base_state != "disabled" && row["requires_sign_in"] == true).then(|| {
        let expires = date(&row["access_token_expires_at"]);
        if row["renewal_state"] == "expired_sign_in_required"
            || expires.is_some_and(|time| time <= now)
        {
            Renewal::Expired
        } else if row["renewal_state"] == "sign_in_required" {
            Renewal::Valid(expires)
        } else {
            Renewal::Required
        }
    });
    let diagnostic = (base_state == "error")
        .then(|| masked_diagnostic(&row["status_message"], &secrets))
        .flatten();
    let count = |name: &str| row[name].as_u64().unwrap_or(0);
    let buckets = row["recent_requests"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter(|value| value.is_object())
        .take(6);
    let recent = buckets.fold((0u64, 0u64), |(success, failed), entry| {
        (
            success.saturating_add(entry["success"].as_u64().unwrap_or(0)),
            failed.saturating_add(entry["failed"].as_u64().unwrap_or(0)),
        )
    });
    Account {
        provider,
        label,
        base_state,
        until,
        renewal,
        cooldown_reason,
        diagnostic,
        model_cooldowns,
        priority: row["priority"].as_i64(),
        recent,
        total: (count("success"), count("failed")),
        usage,
        quota_supported: false,
        plugin: false,
        live: None,
    }
}

pub(super) fn bounded_report(text: String) -> String {
    const LIMIT: usize = 12_000;
    const NOTICE: &str = "Additional accounts omitted. Select an endpoint or provider for details.";
    if text.len() <= LIMIT {
        return text;
    }
    let limit = text.floor_char_boundary(LIMIT - NOTICE.len() - 1);
    text[..limit].rfind('\n').map_or_else(
        || NOTICE.into(),
        |end| format!("{}\n{NOTICE}", &text[..end]),
    )
}

fn utc(time: DateTime<Utc>) -> String {
    time.format("%b %d %H:%M UTC").to_string()
}

fn age(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (now - at).num_seconds().max(0);
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn render(
    view: &View,
    group: Option<&str>,
    detail: bool,
    live: bool,
    from_cache: bool,
    latest: Option<&Version>,
) -> String {
    let mut lines = Vec::new();
    let now = Utc::now();
    if from_cache {
        lines.push(format!("Cached {}s ago", view.at.elapsed().as_secs()));
    }
    if view.timed_out {
        lines.push(
            "Quota check reached its 60-second deadline. Some accounts could not be checked."
                .into(),
        );
    }
    if let Some(version) = &view.version {
        lines.push(format!("CLIProxyAPI {}", version.display));
        if let Some(latest) = latest.filter(|latest| latest.order > version.order) {
            lines.push(format!("CLIProxyAPI {} available", latest.display));
        }
    }
    let eligible =
        |account: &&Account| !live || account.quota_supported && account.state(now) != "disabled";
    let mut groups = BTreeMap::<&str, Vec<&Account>>::new();
    for account in view
        .accounts
        .iter()
        .filter(eligible)
        .filter(|account| account.matches(group))
    {
        groups.entry(&account.provider).or_default().push(account);
    }
    if groups.is_empty() {
        lines.push(if live {
            "No matching accounts with live quota".into()
        } else {
            "No matching accounts".into()
        });
        if group.is_some() {
            let mut providers = view
                .accounts
                .iter()
                .filter(eligible)
                .map(|account| account.provider.as_str())
                .collect::<BTreeSet<_>>();
            if live
                && view
                    .accounts
                    .iter()
                    .filter(eligible)
                    .any(|account| account.plugin)
            {
                providers.insert("plugin");
            }
            if !providers.is_empty() {
                let choices = providers
                    .into_iter()
                    .take(12)
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!("Available providers · {choices}"));
            }
        }
    }
    let show_accounts = live || group.is_some();
    for (group, mut accounts) in groups {
        let noun = if accounts.len() == 1 {
            "account"
        } else {
            "accounts"
        };
        let heading = format!("{} · {} {noun}", group_label(group), accounts.len());
        if live {
            let mut ranked: Vec<_> = accounts
                .drain(..)
                .map(|account| (account.availability(now), account))
                .collect();
            ranked.sort_by(|(left, left_account), (right, right_account)| {
                left.partial_cmp(right)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| left_account.label.cmp(&right_account.label))
            });
            let mut room = 0;
            let mut out = 0;
            let mut failed = 0;
            let mut deferred = 0;
            let mut next_free = None;
            for (availability, account) in ranked {
                match availability {
                    Availability::Room(_) => room += 1,
                    Availability::Out { reset, .. } => {
                        out += 1;
                        if let Some(reset) = reset {
                            next_free =
                                Some(next_free.map_or(reset, |prior| std::cmp::min(prior, reset)));
                        }
                    }
                    Availability::Failed => failed += 1,
                    Availability::Deferred => deferred += 1,
                }
                accounts.push(account);
            }
            let mut heading = format!("{heading} · {room} have room");
            if out > 0 {
                let _ = write!(heading, " · {out} out");
                if let Some(reset) = next_free {
                    let _ = write!(heading, " (next free {})", utc(reset));
                }
            }
            if failed > 0 {
                let _ = write!(heading, " · {failed} failed");
            }
            if deferred > 0 {
                let _ = write!(heading, " · {deferred} not checked");
            }
            lines.push(heading);
        } else {
            lines.push(health_summary(heading, &accounts, now, detail));
        }
        if !show_accounts {
            continue;
        }
        let omitted = accounts.len().saturating_sub(50);
        lines.extend(
            accounts
                .into_iter()
                .take(50)
                .map(|account| account_row(account, now, live)),
        );
        if omitted > 0 {
            lines.push(format!("  {omitted} more accounts omitted"));
        }
    }
    bounded_report(lines.join("\n"))
}

fn health_summary(
    mut heading: String,
    accounts: &[&Account],
    now: DateTime<Utc>,
    detail: bool,
) -> String {
    let mut counts = BTreeMap::new();
    let mut recent = (0u64, 0u64);
    let mut next_retry = None;
    let mut next_free = None;
    let mut sign_in = 0;
    for account in accounts {
        let state = account.state(now);
        *counts.entry(state).or_insert(0) += 1;
        match state {
            "cooling" => {
                next_retry = next_retry.into_iter().chain(account.until).min();
            }
            "limited" => {
                next_free = next_free
                    .into_iter()
                    .chain(account.usage.out_until(now).flatten())
                    .min();
            }
            _ => {}
        }
        sign_in += usize::from(account.renewal.is_some());
        recent.0 = recent.0.saturating_add(account.recent.0);
        recent.1 = recent.1.saturating_add(account.recent.1);
    }
    for (state, n) in counts {
        let _ = write!(heading, " · {n} {state}");
        let next = match state {
            "cooling" => next_retry.map(|time| ("retry", time)),
            "limited" => next_free.map(|time| ("free", time)),
            _ => None,
        };
        if let Some((word, next)) = next {
            let _ = write!(heading, " (next {word} {})", utc(next));
        }
    }
    if sign_in > 0 {
        let verb = if sign_in == 1 { "requires" } else { "require" };
        let _ = write!(heading, " · {sign_in} {verb} sign-in");
    }
    if detail {
        let _ = write!(heading, " · last hour {}/{} ok/failed", recent.0, recent.1);
    }
    heading
}

fn account_row(account: &Account, now: DateTime<Utc>, live: bool) -> String {
    let mut row = format!("  {}", account.label);
    let state = account.state(now);
    let checked = matches!(account.live, Some(Live::Checked));
    if live && checked && account.usage.exhausted(now) {
        row.push_str(" · OUT");
    }
    if !live || !matches!(state, "active" | "limited") {
        let _ = write!(row, " · {state}");
    }
    let until = match state {
        "cooling" => account.until,
        "limited" => account.usage.out_until(now).flatten(),
        _ => None,
    };
    if let Some(time) = until {
        let _ = write!(row, " until {}", utc(time));
    }
    if state == "cooling"
        && let Some(reason) = &account.cooldown_reason
    {
        let _ = write!(row, " ({reason})");
    }
    if state == "error"
        && let Some(diagnostic) = &account.diagnostic
    {
        let _ = write!(row, " ({diagnostic})");
    }
    if let Some(renewal) = account.renewal {
        row.push_str(" · sign in again");
        let validity = if state == "active" {
            "serving"
        } else {
            "token valid"
        };
        match renewal.effective(now) {
            Renewal::Valid(Some(expiry)) => {
                let _ = write!(row, " ({validity} until {})", utc(expiry));
            }
            Renewal::Valid(None) => {
                let _ = write!(row, " ({validity}, expiry unknown)");
            }
            Renewal::Expired => row.push_str(" (expired)"),
            Renewal::Required => {}
        }
    }
    if live && checked && !account.usage.exhausted(now) {
        let limits = account.usage.scoped_limits(now);
        if !limits.is_empty() {
            let _ = write!(
                row,
                " · out: {}",
                limits.into_iter().collect::<Vec<_>>().join(", ")
            );
        }
    }
    let model_cooldowns = account
        .model_cooldowns
        .iter()
        .filter(|time| **time > now)
        .count();
    if model_cooldowns > 0 {
        let _ = write!(row, " · {model_cooldowns} models cooling");
    }
    if let Some(priority) = account.priority {
        let _ = write!(row, " · priority {priority}");
    }
    if !live {
        let _ = write!(
            row,
            " · last hour {}/{} · total {}/{} ok/failed",
            account.recent.0, account.recent.1, account.total.0, account.total.1
        );
    }
    // Recorded figures have different provenance from an on-demand vendor result.
    if !live || checked {
        append_usage(&mut row, &account.usage, now, live);
    }
    if live {
        row.push_str(" · ");
        row.push_str(match account.live {
            Some(Live::Checked) => "live",
            Some(Live::Failed(reason) | Live::Deferred(reason)) => reason,
            None => "Quota check skipped",
        });
    }
    if let Some(observed) = account.usage.observed {
        if live && checked {
            let _ = write!(row, " {}", utc(observed));
        } else if !live && !account.usage.windows.is_empty() {
            let _ = write!(
                row,
                " · last seen {} ({} ago)",
                utc(observed),
                age(observed, now)
            );
        }
    }
    row
}

fn append_usage(row: &mut String, usage: &Usage, now: DateTime<Utc>, live: bool) {
    if let Some(plan) = &usage.plan {
        let _ = write!(row, " · {plan}");
    }
    for window in &usage.windows {
        if let Some(used) = window.used {
            let percent = used.floor() as u8;
            let _ = write!(row, " · {} {percent}% used", window.label);
        } else {
            let _ = write!(row, " · {} no figure yet", window.label);
        }
        let reset_from = if live { 80.0 } else { 100.0 };
        if (window.used.is_some_and(|used| used >= reset_from) || live && window.used.is_none())
            && let Some(reset) = window.reset.filter(|reset| *reset > now)
        {
            let _ = write!(row, " → {}", utc(reset));
        }
    }
    if live {
        for item in &usage.extras {
            let _ = write!(row, " · {item}");
        }
        if let Some(until) = usage.subscription_until {
            let past = if until <= now { " (past)" } else { "" };
            let _ = write!(row, " · subscription until {}{past}", until.format("%b %d"));
        }
    }
}

#[cfg(test)]
mod tests;
