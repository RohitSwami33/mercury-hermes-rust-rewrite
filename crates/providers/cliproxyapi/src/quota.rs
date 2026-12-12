//! Read-only quota probes through CLIProxyAPI. The proxy substitutes its own account token.
mod usage;
pub(super) use usage::{Usage, iso, recorded};

use super::catalog::{ReadError, read, request};
use mercury_engine::cliproxyapi::url;
use chrono::{DateTime, Utc};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use std::{
    sync::atomic::{AtomicBool, AtomicU16, Ordering},
    time::{Duration, Instant},
};

const V8_API: &str = "/v8/management/requests/api-call";
const V0_API: &str = "/v0/management/api-call";
const MAX_REPLY: usize = 1024 * 1024;
const MAX_BODY: usize = 256 * 1024;
const TOKEN: &str = "Bearer $TOKEN$";

const CLAUDE_USAGE: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_PROFILE: &str = "https://api.anthropic.com/api/oauth/profile";
const CODEX_USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";
const XAI_WEEKLY: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const XAI_MONTHLY: &str = "https://cli-chat-proxy.grok.com/v1/billing";
const ANTIGRAVITY_USAGE: [&str; 3] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
    "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:retrieveUserQuotaSummary",
    "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
];
const ANTIGRAVITY_TIER: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const DEVIN_STATUS: &str =
    "https://server.codeium.com/exa.seat_management_pb.SeatManagementService/GetUserStatus";
const KIMI_COM: &str = "https://api.kimi.com/coding/v1/usages";
const KIMI_AI: &str = "https://api.kimi.ai/coding/v1/usages";

fn shape(value: &Value, max: usize, punctuation: &[u8]) -> Option<String> {
    let value = value.as_str()?;
    (!value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || punctuation.contains(&byte)))
    .then(|| value.to_owned())
}

#[derive(Clone)]
pub(super) enum Adapter {
    Claude,
    Codex { account: Option<String> },
    Xai,
    Antigravity { project: Option<String> },
    Devin,
    Kimi { ai: bool },
    Plugin { id: String },
}

impl Adapter {
    pub fn from_listing(provider: &str, row: &Value) -> Option<Self> {
        Some(match provider {
            "claude" => Self::Claude,
            "codex" => Self::Codex {
                account: shape(&row["id_token"]["chatgpt_account_id"], 64, b"_-"),
            },
            "xai" => Self::Xai,
            "antigravity" => Self::Antigravity {
                project: shape(&row["project_id"], 128, b"._:-"),
            },
            "devin" => Self::Devin,
            "kimi" => Self::Kimi {
                ai: ["provider", "type", "name"].iter().any(|field| {
                    row[field].as_str().is_some_and(|name| {
                        let name = name.trim().to_ascii_lowercase();
                        matches!(name.as_str(), "kimi-ai" | "kimi.ai")
                            || *field == "name"
                                && (name.contains("kimi-ai") || name.contains("kimi.ai"))
                    })
                }),
            },
            "meta" => return None,
            _ if row["supports_quota"] == true
                || row["supports_quota"].as_str().is_some_and(|value| {
                    matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1")
                }) =>
            {
                let id = shape(&row["quota_plugin_id"], 64, b"._-")
                    .filter(|id| !matches!(id.as_str(), "." | ".."))?;
                Self::Plugin { id }
            }
            _ => return None,
        })
    }

    pub fn plugin(&self) -> bool {
        matches!(self, Self::Plugin { .. })
    }

    pub fn target(self, row: &Value) -> Option<Target> {
        Some(Target {
            index: shape(&row["auth_index"], 128, b"._:-")?,
            adapter: self,
        })
    }
}

#[derive(Clone)]
pub(super) struct Target {
    pub index: String,
    adapter: Adapter,
}

pub(super) enum Failure {
    Management(ReadError),
    Vendor(&'static str),
    Deferred,
    MissingProject,
    MissingApiCall,
    Empty,
}

impl Failure {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Management(ReadError::Http(StatusCode::NOT_FOUND)) => {
                "Quota route or account unavailable"
            }
            Self::Management(ReadError::Payload) => "Could not read the quota response",
            Self::Management(_) => "CLIProxyAPI quota request failed",
            Self::Vendor(message) => message,
            Self::Deferred => "Quota check deferred",
            Self::MissingProject => "CLIProxyAPI lists no Antigravity project ID",
            Self::MissingApiCall => "CLIProxyAPI does not support live quota API calls",
            Self::Empty => "Vendor returned no quota figures",
        }
    }

    pub fn auth_status(&self) -> Option<StatusCode> {
        match self {
            Self::Management(ReadError::Http(
                status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            )) => Some(*status),
            _ => None,
        }
    }
}

enum ApiPath {
    V8,
    V0,
    Missing,
}

pub(super) struct Runner<'a> {
    client: &'a Client,
    root: &'a Url,
    key: &'a str,
    deadline: Instant,
    api_path: OnceCell<ApiPath>,
    authenticated: AtomicBool,
    denied: AtomicU16,
}

impl<'a> Runner<'a> {
    pub fn new(
        client: &'a Client,
        root: &'a Url,
        key: &'a str,
        budget: Duration,
    ) -> Self {
        Self {
            client,
            root,
            key,
            deadline: Instant::now() + budget,
            api_path: OnceCell::new(),
            authenticated: AtomicBool::new(false),
            denied: AtomicU16::new(0),
        }
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub fn authenticated(&self) -> bool {
        self.authenticated.load(Ordering::Relaxed)
    }

    fn quota_request_timeout(&self) -> Result<Duration, Failure> {
        if let Ok(status) = StatusCode::from_u16(self.denied.load(Ordering::Relaxed)) {
            return Err(Failure::Management(ReadError::Http(status)));
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::Deferred);
        }
        Ok(left.min(Duration::from_secs(15)))
    }

    fn management<T>(&self, result: Result<T, ReadError>) -> Result<T, Failure> {
        match &result {
            Err(ReadError::Http(status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN))) => {
                self.denied.store(status.as_u16(), Ordering::Relaxed);
            }
            Ok(_) => self.authenticated.store(true, Ordering::Relaxed),
            _ => {}
        }
        result.map_err(Failure::Management)
    }

    async fn vendor(
        &self,
        target: &Target,
        vendor_url: &'static str,
        headers: Value,
        data: Option<Value>,
    ) -> Result<Value, Failure> {
        let mut command = json!({
            "auth_index":target.index, "method":if data.is_some() { "POST" } else { "GET" },
            "url":vendor_url, "header":headers
        });
        if let Some(data) = data {
            command["data"] = Value::String(data.to_string());
        }
        let send = async |path: &str| {
            let timeout = self.quota_request_timeout()?;
            let endpoint = url(self.root, path);
            self.management(
                read::<ApiReply>(
                    self.client
                        .post(endpoint)
                        .bearer_auth(self.key)
                        .header("accept", "application/json")
                        .timeout(timeout)
                        .json(&command),
                    MAX_REPLY,
                )
                .await,
            )
        };
        // A plugin quota GET can prove authorization before any vendor POST. Serialize
        // route negotiation independently so parallel vendor probes cannot retry a missing route.
        let mut first_reply = None;
        let path = self
            .api_path
            .get_or_try_init(|| async {
                let path = match send(V8_API).await {
                    Err(Failure::Management(ReadError::Http(StatusCode::NOT_FOUND))) => {
                        match send(V0_API).await {
                            Err(Failure::Management(ReadError::Http(StatusCode::NOT_FOUND))) => {
                                ApiPath::Missing
                            }
                            reply => {
                                first_reply = Some(reply?);
                                ApiPath::V0
                            }
                        }
                    }
                    reply => {
                        first_reply = Some(reply?);
                        ApiPath::V8
                    }
                };
                Ok::<_, Failure>(path)
            })
            .await?;
        let reply = match (first_reply, path) {
            (Some(reply), _) => reply,
            (None, ApiPath::V8) => send(V8_API).await?,
            (None, ApiPath::V0) => send(V0_API).await?,
            (None, ApiPath::Missing) => return Err(Failure::MissingApiCall),
        };
        if matches!(reply.status_code, 401 | 403) {
            return Err(Failure::Vendor(
                if matches!(target.adapter, Adapter::Devin) {
                    "Devin rejected the account token"
                } else {
                    "Vendor rejected the account token"
                },
            ));
        }
        if reply.status_code == 429 {
            return Err(Failure::Vendor("Vendor rate limited the quota check"));
        }
        if !(200..300).contains(&reply.status_code) || reply.body.len() > MAX_BODY {
            return Err(Failure::Vendor("Quota unavailable"));
        }
        serde_json::from_str(&reply.body).map_err(|_| Failure::Vendor("Invalid quota reply"))
    }

    async fn plugin(&self, id: &str, target: &Target) -> Result<Value, Failure> {
        let timeout = self.quota_request_timeout()?;
        let mut endpoint = url(self.root, &format!("/v8/management/plugins/{id}/quota"));
        endpoint
            .query_pairs_mut()
            .append_pair("auth_index", &target.index);
        self.management(
            read(
                request(self.client, endpoint, self.key).timeout(timeout),
                MAX_REPLY,
            )
            .await,
        )
    }

    async fn tier(
        &self,
        target: &Target,
        endpoint: &'static str,
        headers: Value,
        body: Option<Value>,
        parser: fn(&Value) -> Option<String>,
    ) -> Result<Option<String>, Failure> {
        match self.vendor(target, endpoint, headers, body).await {
            Ok(body) => Ok(parser(&body)),
            Err(error) if error.auth_status().is_some() => Err(error),
            Err(_) => Ok(None),
        }
    }

    pub async fn probe(&self, target: &Target, now: DateTime<Utc>) -> Result<Usage, Failure> {
        let mut usage = match &target.adapter {
            Adapter::Claude => {
                let headers = json!({"Authorization":TOKEN,"Content-Type":"application/json",
                    "User-Agent":"claude-cli/2.1.280 (external, cli)","anthropic-beta":"oauth-2025-04-20"});
                let mut usage_headers = headers.clone();
                usage_headers["Accept"] = json!("application/json");
                let mut usage = usage::claude(&self.vendor(target, CLAUDE_USAGE, usage_headers, None).await?);
                if usage.present() {
                    usage.plan = self.tier(target, CLAUDE_PROFILE, headers, None, usage::claude_tier).await?;
                }
                usage
            }
            Adapter::Codex { account } => {
                let mut headers = json!({"Authorization":TOKEN,"Content-Type":"application/json",
                    "User-Agent":"codex-tui/0.149.1 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.149.1)"});
                if let Some(account) = account { headers["Chatgpt-Account-Id"] = json!(account); }
                usage::codex(&self.vendor(target, CODEX_USAGE, headers, None).await?, now)
            }
            Adapter::Xai => {
                let headers = json!({"Authorization":TOKEN, "x-xai-token-auth":"xai-grok-cli",
                    "x-grok-client-version":"1.0.70","accept":"*/*",
                    "user-agent":"grok-pager/1.0.70 grok-shell/1.0.70 (macos; aarch64)"});
                let mut error = None;
                let mut replies = Vec::with_capacity(2);
                for endpoint in [XAI_WEEKLY, XAI_MONTHLY] {
                    match self.vendor(target, endpoint, headers.clone(), None).await {
                        Ok(body) => replies.push(body),
                        Err(failure @ Failure::Vendor(_)) => { error.get_or_insert(failure); replies.push(Value::Null); }
                        Err(failure) => return Err(failure),
                    }
                }
                let usage = usage::xai(&replies[0], &replies[1]);
                if !usage.present() && let Some(error) = error { return Err(error); }
                usage
            }
            Adapter::Antigravity { project } => {
                let project = project.as_deref().ok_or(Failure::MissingProject)?;
                let headers = json!({"Authorization":TOKEN,"Content-Type":"application/json",
                    "User-Agent":"antigravity/hub/2.23.0 darwin/arm64"});
                let mut result = Err(Failure::Empty);
                for endpoint in ANTIGRAVITY_USAGE {
                    match self.vendor(target, endpoint, headers.clone(), Some(json!({"project":project}))).await {
                        Ok(body) => {
                            let usage = usage::grouped(&body, true);
                            if usage.present() { result = Ok(usage); break; }
                            result = Err(Failure::Empty);
                        }
                        Err(failure @ Failure::Vendor(_)) => result = Err(failure),
                        Err(failure) => return Err(failure),
                    }
                }
                let mut usage = result?;
                usage.plan = self.tier(target, ANTIGRAVITY_TIER, headers,
                    Some(json!({"metadata":{"ideType":"ANTIGRAVITY"}})), usage::antigravity_tier).await?;
                usage
            }
            Adapter::Devin => usage::devin(&self.vendor(target, DEVIN_STATUS,
                json!({"Content-Type":"application/json","Connect-Protocol-Version":"1"}),
                Some(json!({"metadata":{
                    "ideName":"chisel","ideVersion":"3000.10.21","apiKey":"$TOKEN$",
                    "locale":"en","os":"darwin","extensionVersion":"3000.10.21","clientName":"chisel"
                }}))).await?),
            Adapter::Kimi { ai } => usage::kimi(&self.vendor(target,
                if *ai { KIMI_AI } else { KIMI_COM },
                json!({"Authorization":TOKEN}),
                None).await?, now),
            Adapter::Plugin { id } => usage::grouped(&self.plugin(id, target).await?, false),
        };
        if !usage.present() {
            return Err(Failure::Empty);
        }
        let identifier = match &target.adapter {
            Adapter::Codex { account } => account.as_deref(),
            Adapter::Antigravity { project } => project.as_deref(),
            Adapter::Plugin { id } => Some(id.as_str()),
            _ => None,
        };
        let safe = |text: &str| {
            let text = text.to_ascii_lowercase();
            ![Some(self.key), Some(target.index.as_str()), identifier]
                .into_iter()
                .flatten()
                .any(|value| {
                    let value = value.to_ascii_lowercase();
                    if value.len() < 4 {
                        text == value
                    } else {
                        text.contains(&value)
                    }
                })
        };
        usage.windows.retain(|window| {
            safe(&window.label) && window.group_name.as_deref().is_none_or(safe)
        });
        if !usage.present() {
            return Err(Failure::Empty);
        }
        usage.extras.retain(|extra| safe(extra));
        usage.plan = usage.plan.filter(|plan| safe(plan));
        usage.observed = Some(Utc::now());
        Ok(usage)
    }
}

#[derive(Deserialize)]
struct ApiReply {
    status_code: u16,
    #[serde(default)]
    body: String,
}
