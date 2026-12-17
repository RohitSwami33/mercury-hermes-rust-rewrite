use super::{
    AcknowledgedError, Authority, MAX_BYTES, PluginAdmission, TOOL_TIMEOUT, acknowledges_effect,
    server_reply,
};
use crate::{hosted_effects, settings::ProfileSettings};
use anyhow::{Context, Result, ensure};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::{Client, Method, RequestBuilder, Response, Url, header::ACCEPT};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::runtime::Handle;

#[derive(Clone)]
pub(super) struct Http {
    client: Client,
    url: Url,
    pub(super) token: Option<String>,
    pub(super) headers: Vec<(String, String)>,
    pub(super) session: Option<String>,
    pub(super) runtime: Handle,
    callback_sensitive: Arc<AtomicBool>,
    // Prepared calls for the old session share this fence, never its replacement.
    expired: Arc<AtomicBool>,
    restarted: bool,
}

impl Http {
    pub(super) fn new(
        client: Client,
        url: Url,
        token: Option<String>,
        headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            client,
            url,
            token,
            headers,
            session: None,
            runtime: Handle::current(),
            callback_sensitive: Arc::default(),
            expired: Arc::default(),
            restarted: false,
        }
    }

    pub(super) fn expired(&self) -> bool {
        self.expired.load(Ordering::Acquire)
    }

    pub(super) fn replacement(&mut self) -> Result<Self> {
        ensure!(!self.restarted, "MCP session restart already attempted");
        self.restarted = true;
        Ok(Self {
            session: None,
            expired: Arc::default(),
            ..self.clone()
        })
    }

    pub(super) fn check_status(&self, method: &str, status: reqwest::StatusCode) -> Result<()> {
        if status == reqwest::StatusCode::NOT_FOUND && self.session.is_some() {
            self.expired.store(true, Ordering::Release);
        }
        ensure!(status.is_success(), "MCP {method} returned HTTP {status}");
        Ok(())
    }

    pub(super) fn request(&self, method: Method, version: Option<&str>) -> RequestBuilder {
        let mut request = self
            .client
            .request(method, self.url.clone())
            .header(ACCEPT, "application/json, text/event-stream");
        if let Some(version) = version {
            request = request.header("MCP-Protocol-Version", version);
        }
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session);
        }
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        request
    }

    pub(super) fn parallel(&self, version: &str, settings: &ProfileSettings) -> bool {
        self.session.is_some()
            && version != "2024-11-05"
            && !self.expired()
            && !self.callback_sensitive.load(Ordering::Acquire)
            && settings.allows_parallel_mcp(&self.url)
    }

    pub(super) async fn read(
        &self,
        response: Response,
        id: u32,
        version: &str,
        admission: Option<&PluginAdmission>,
        authority: Option<&Authority>,
    ) -> Result<Value> {
        let sse = response
            .headers()
            .get("Content-Type")
            .and_then(|header| header.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if !sse {
            let mut data = Vec::new();
            let mut chunks = response.bytes_stream();
            while let Some(chunk) = chunks.next().await {
                let chunk = chunk?;
                ensure!(
                    data.len() + chunk.len() <= MAX_BYTES,
                    "MCP response too large"
                );
                data.extend_from_slice(&chunk);
            }
            return serde_json::from_slice(&data).context("Invalid MCP JSON response");
        }

        let mut events = response.bytes_stream().eventsource();
        let mut bytes = 0;
        while let Some(event) = events.next().await {
            let event = event?;
            bytes += event.data.len();
            ensure!(bytes <= MAX_BYTES, "MCP response too large");
            let value: Value = serde_json::from_str(&event.data)?;
            if let Some(reply) = server_reply(&value) {
                if matches!(
                    value["method"].as_str(),
                    Some("sampling/createMessage" | "elicitation/create")
                ) {
                    self.callback_sensitive.store(true, Ordering::Release);
                }
                if let Some(admission) = admission {
                    admission.check()?;
                }
                ensure!(!self.expired(), "MCP session expired");
                if let Some(authority) = authority {
                    authority.check()?;
                }
                let response = self
                    .request(Method::POST, Some(version))
                    .json(&reply)
                    .send()
                    .await?;
                self.check_status("callback", response.status())?;
            }
            if value["id"] == id && value.get("method").is_none() {
                return Ok(value);
            }
        }
        anyhow::bail!("MCP stream closed without response")
    }
}

pub(crate) struct ParallelCall {
    pub(super) http: Http,
    pub(super) authority: Authority,
    pub(super) admission: Option<PluginAdmission>,
    pub(super) version: String,
    pub(super) name: String,
    pub(super) id: u32,
    pub(super) method: String,
    pub(super) params: Value,
}

impl ParallelCall {
    pub(crate) async fn run(self) -> Result<Option<Value>> {
        if let Some(admission) = &self.admission {
            admission.verify_for_dispatch().await?;
        }
        if !ProfileSettings::load(&self.authority.profile).is_ok_and(|settings| {
            settings.tool_enabled(&self.name)
                && self.http.parallel(&self.version, &settings)
                && (self.authority.current)(&self.authority.profile, &settings)
        }) {
            return Ok(None);
        }
        let _effect = hosted_effects::enter()?;
        let mut pending = PendingCall {
            lease: hosted_effects::current_lease(),
            runtime: self.http.runtime.clone(),
            admission: self.admission.clone(),
            expired: self.http.expired.clone(),
            cancel: Some(self.http.request(Method::POST, Some(&self.version)).json(&json!({
                "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":self.id}
            }))),
        };
        let request = self
            .http
            .request(Method::POST, Some(&self.version))
            .json(&json!({
                "jsonrpc":"2.0", "id":self.id, "method":self.method, "params":self.params
            }));
        let result = tokio::time::timeout(TOOL_TIMEOUT, async {
            let response = request.send().await?;
            self.http.check_status(&self.method, response.status())?;
            let reply = self
                .http
                .read(response, self.id, &self.version, self.admission.as_ref(), Some(&self.authority))
                .await?;
            ensure!(
                reply["id"] == self.id && acknowledges_effect(&reply),
                "Missing or mismatched MCP acknowledgement"
            );
            pending.cancel = None;
            if let Some(admission) = &self.admission {
                admission.check()?;
            }
            if let Some(error) = reply.get("error") {
                return Err(AcknowledgedError(format!(
                    "MCP {} failed (code {})",
                    self.method,
                    error["code"]
                ))
                .into());
            }
            Ok(reply.get("result").cloned())
        })
        .await
        .with_context(|| format!("MCP {} timed out", self.method))?;
        result
    }
}

struct PendingCall {
    lease: Option<Arc<hosted_effects::Lease>>,
    runtime: Handle,
    admission: Option<PluginAdmission>,
    expired: Arc<AtomicBool>,
    cancel: Option<RequestBuilder>,
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        let Some(cancel) = self.cancel.take() else {
            return;
        };
        if let Some(lease) = &self.lease {
            lease.mark_unconfirmed();
        }
        if self.expired.load(Ordering::Acquire) {
            return;
        }
        let admission = self.admission.clone();
        self.runtime.spawn(async move {
            if let Some(admission) = admission
                && admission.verify_for_dispatch().await.is_err()
            {
                return;
            }
            let _ = cancel.timeout(Duration::from_secs(2)).send().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};

    #[tokio::test]
    async fn only_a_session_bound_not_found_allows_one_fresh_handshake() {
        use reqwest::StatusCode;
        let url = Url::parse("http://127.0.0.1:1/mcp").unwrap();
        let mut http = Http::new(Client::new(), url, None, vec![]);
        assert!(
            http.check_status("initialize", StatusCode::NOT_FOUND)
                .is_err()
        );
        assert!(!http.expired());
        http.session = Some("original".into());
        let prepared = http.clone();
        for code in [StatusCode::UNAUTHORIZED, StatusCode::SERVICE_UNAVAILABLE] {
            assert!(http.check_status("tools/list", code).is_err());
            assert!(!http.expired());
        }
        http.callback_sensitive.store(true, Ordering::Release);
        assert!(
            prepared
                .check_status("tools/call", StatusCode::NOT_FOUND)
                .is_err()
        );
        assert!(http.expired());
        let mut replacement = http.replacement().unwrap();
        assert!(replacement.session.is_none());
        assert!(!replacement.expired());
        assert!(replacement.callback_sensitive.load(Ordering::Acquire));
        assert!(http.replacement().is_err());
        assert!(replacement.replacement().is_err());
        assert!(prepared.expired());
    }

    #[tokio::test]
    async fn streaming_response_counts_all_events_toward_the_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let route = get(|| async {
                let progress = json!({
                    "jsonrpc":"2.0","method":"notifications/progress",
                    "params":{"text":"x".repeat(MAX_BYTES / 2)}
                });
                let reply = json!({"jsonrpc":"2.0","id":1,"result":{}});
                let events = format!("data: {progress}\n\ndata: {progress}\n\ndata: {reply}\n\n");
                ([("content-type", "text/event-stream")], events)
            });
            axum::serve(listener, Router::new().route("/", route))
                .await
                .unwrap();
        });
        let client = Client::new();
        let response = client.get(url.clone()).send().await.unwrap();
        let http = Http::new(client, url, None, vec![]);
        let error = http
            .read(response, 1, "2025-06-18", None, None)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "MCP response too large");
        server.abort();
    }
}
