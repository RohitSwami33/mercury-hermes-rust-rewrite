//! Outgoing credentials belong to a configured profile, never to a URL supplied by a caller or card.
use std::{
    fs::OpenOptions,
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    time::Duration,
};

use a2a::{
    AgentCard, CancelTaskRequest, GetTaskRequest, JsonRpcRequest, JsonRpcResponse, Role,
    SendMessageRequest, SendMessageResponse, Task, TaskState, methods,
};
use anyhow::{Result, anyhow, bail, ensure};
use reqwest::{Client, RequestBuilder, Url};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_TOKEN: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    url: String,
    token_file: String,
}

impl Remote {
    pub fn validate(&self) -> Result<()> {
        self.endpoints().map(|_| ())
    }

    fn endpoints(&self) -> Result<(Url, Url)> {
        // Validate before URL parsing can normalize dot segments or backslashes away.
        let component = |s: &str| {
            !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        ensure!(component(&self.token_file), "invalid A2A token filename");
        let raw = self.url.strip_suffix('/').unwrap_or(&self.url);
        let invalid = || anyhow!("invalid A2A profile URL");
        let mut parts = raw.split_once("://").ok_or_else(invalid)?.1.split('/');
        let host = parts.next().unwrap_or_default();
        ensure!(
            !host.is_empty()
                && !host.contains(['@', '\\', '%', '?', '#'])
                && !host.chars().any(|c| c.is_whitespace() || c.is_control())
                && parts.all(component),
            "invalid A2A profile URL"
        );
        let base = Url::parse(&format!("{raw}/")).map_err(|_| invalid())?;
        let host = base.host_str().ok_or_else(invalid)?;
        let loopback = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        ensure!(
            base.scheme() == "https" || (base.scheme() == "http" && loopback),
            "A2A requires HTTPS except on loopback"
        );
        Ok((
            base.join(".well-known/agent-card.json")
                .map_err(|_| invalid())?,
            base.join("a2a").map_err(|_| invalid())?,
        ))
    }

    pub async fn forward(&self, home: &Path, method: &str, params: Value) -> Result<Value> {
        let (discovery, endpoint) = self.endpoints()?;
        let request = request(method, params)?;
        let path = home.join(&self.token_file);
        let token = tokio::task::spawn_blocking(move || read_token(&path))
            .await
            .map_err(|_| anyhow!("A2A token unavailable"))??;
        let client = Client::builder()
            .no_proxy()
            .resolve_to_addrs(
                "localhost",
                &[
                    (Ipv4Addr::LOCALHOST, 0).into(),
                    (Ipv6Addr::LOCALHOST, 0).into(),
                ],
            )
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| anyhow!("A2A transport unavailable"))?;
        let card: Value = fetch(client.get(discovery), &token).await?;
        check_card(&card, &endpoint)?;
        let Some(request) = request else {
            return public_value(card, &token);
        };
        // Only post to our configured endpoint. The card cannot redirect credentials even within an origin.
        let response = fetch(client.post(endpoint).json(&request), &token).await?;
        public_value(result(&request, response)?, &token)
    }
}

fn read_token(path: &Path) -> Result<String> {
    let invalid = || anyhow!("A2A token unavailable");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(std::ops::BitOr::bitor(libc::O_NONBLOCK, libc::O_NOFOLLOW));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).map_err(|_| invalid())?;
    ensure!(
        file.metadata().is_ok_and(|m| m.is_file()),
        "A2A token unavailable"
    );
    let mut token = String::new();
    file.take((MAX_TOKEN + 1) as u64)
        .read_to_string(&mut token)
        .map_err(|_| invalid())?;
    ensure!(token.len() <= MAX_TOKEN, "invalid A2A credential");
    token.truncate(token.trim_end_matches(['\r', '\n']).len());
    ensure!(
        !token.is_empty()
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)),
        "invalid A2A credential"
    );
    Ok(token)
}

fn request(method: &str, params: Value) -> Result<Option<JsonRpcRequest>> {
    let invalid = || anyhow!("invalid A2A parameters");
    let valid = match method {
        "Discover" => {
            ensure!(
                params.is_null() || params.as_object().is_some_and(|o| o.is_empty()),
                "invalid discovery parameters"
            );
            return Ok(None);
        }
        methods::SEND_MESSAGE => {
            let send = SendMessageRequest::deserialize(&params).map_err(|_| invalid())?;
            send.tenant.is_none()
                && send.message.role == Role::User
                && !send.message.message_id.trim().is_empty()
                && !send.message.parts.is_empty()
                && send
                    .message
                    .parts
                    .iter()
                    .all(|p| p.as_text().is_some_and(|s| !s.trim().is_empty()))
                && send.configuration.as_ref().is_none_or(|c| {
                    c.task_push_notification_config.is_none() && c.history_length.unwrap_or(0) >= 0
                })
                && serde_json::to_value(send).map_err(|_| invalid())? == params
        }
        methods::GET_TASK => {
            let get = GetTaskRequest::deserialize(&params).map_err(|_| invalid())?;
            get.tenant.is_none()
                && !get.id.trim().is_empty()
                && get.history_length.unwrap_or(0) >= 0
                && serde_json::to_value(get).map_err(|_| invalid())? == params
        }
        methods::CANCEL_TASK => {
            let cancel = CancelTaskRequest::deserialize(&params).map_err(|_| invalid())?;
            cancel.tenant.is_none()
                && !cancel.id.trim().is_empty()
                && serde_json::to_value(cancel).map_err(|_| invalid())? == params
        }
        _ => bail!("unsupported A2A operation"),
    };
    ensure!(valid, "invalid A2A parameters");
    Ok(Some(JsonRpcRequest::new(
        a2a::new_message_id().into(),
        method,
        Some(params),
    )))
}

async fn fetch<T: DeserializeOwned>(request: RequestBuilder, token: &str) -> Result<T> {
    let mut response = request
        .bearer_auth(token)
        .header(a2a::SVC_PARAM_VERSION, a2a::VERSION)
        .send()
        .await
        .map_err(|_| anyhow!("A2A request failed"))?;
    ensure!(response.status().is_success(), "A2A request refused");
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("A2A read failed"))?
    {
        ensure!(
            chunk.len() <= MAX_RESPONSE - body.len(),
            "A2A response too large"
        );
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| anyhow!("invalid A2A response"))
}

fn check_card(value: &Value, endpoint: &Url) -> Result<()> {
    let card = AgentCard::deserialize(value).map_err(|_| anyhow!("invalid A2A card"))?;
    ensure!(
        card.supported_interfaces.iter().any(|i| {
            i.protocol_binding == a2a::TRANSPORT_PROTOCOL_JSONRPC
                && i.protocol_version == a2a::VERSION
                && i.tenant.is_none()
                && i.url == endpoint.as_str()
        }),
        "A2A card does not advertise the configured interface"
    );
    Ok(())
}

fn result(request: &JsonRpcRequest, response: JsonRpcResponse) -> Result<Value> {
    ensure!(
        response.jsonrpc == "2.0" && response.id == request.id,
        "unexpected A2A reply"
    );
    ensure!(response.error.is_none(), "A2A operation refused");
    let invalid = || anyhow!("invalid A2A result");
    let value = response.result.ok_or_else(invalid)?;
    if request.method == methods::SEND_MESSAGE {
        ensure!(
            value.get("task").is_some() ^ value.get("message").is_some(),
            "invalid A2A result"
        );
        let result = SendMessageResponse::deserialize(&value).map_err(|_| invalid())?;
        if let Some(expected) = request
            .params
            .as_ref()
            .and_then(|p| p["message"]["contextId"].as_str())
        {
            let context = match &result {
                SendMessageResponse::Task(task) => Some(task.context_id.as_str()),
                SendMessageResponse::Message(message) => message.context_id.as_deref(),
            };
            ensure!(context == Some(expected), "unexpected A2A context");
        }
    } else {
        let task = Task::deserialize(&value).map_err(|_| invalid())?;
        ensure!(
            request.params.as_ref().is_some_and(|p| p["id"] == task.id),
            "unexpected A2A task"
        );
        if request.method == methods::CANCEL_TASK {
            ensure!(
                task.status.state == TaskState::Canceled,
                "A2A task was not canceled"
            );
        }
    }
    Ok(value)
}

// A peer can reflect Authorization in a successful JSON payload, including escaped strings and keys.
fn public_value(value: Value, token: &str) -> Result<Value> {
    fn reflected(value: &Value, token: &str) -> bool {
        match value {
            Value::String(s) => s.contains(token),
            Value::Array(a) => a.iter().any(|v| reflected(v, token)),
            Value::Object(o) => o
                .iter()
                .any(|(k, v)| k.contains(token) || reflected(v, token)),
            _ => false,
        }
    }
    ensure!(
        !reflected(&value, token),
        "A2A response contains credentials"
    );
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn remote(url: &str) -> Remote {
        Remote {
            url: url.into(),
            token_file: "peer.token".into(),
        }
    }

    #[test]
    fn refuses_ambiguous_mounts_and_non_local_plaintext() {
        for url in [
            "http://localhost.example",
            "http://192.0.2.1",
            "file:///tmp",
            "https://user@peer",
            "https://pe\ter/profile",
            "https://peer/a/../b",
            "https://peer/%2e%2e",
            "https://peer//worker",
            "https://peer/?key=x",
            "https://peer/#fragment",
            "https://peer\\other",
        ] {
            assert!(remote(url).validate().is_err(), "{url}");
        }
        remote("http://127.0.0.1:9000/p.a_b-c/").validate().unwrap();
        let mut peer = remote("http://[::1]:9000");
        peer.validate().unwrap();
        for name in ["", ".", "..", "../file", "/file", "a/b", "a\\b", "C:secret"] {
            peer.token_file = name.into();
            assert!(peer.validate().is_err());
        }
    }

    #[test]
    fn discovery_matches_normalized_public_and_listener_mounts() {
        let local = "http://LOCALHOST:80/profile/Worker";
        let public = "https://PEER.example:443/profile/Worker/";
        for configured in [None, Some(public)] {
            let card = json!(crate::card(local, configured).unwrap());
            let (_, endpoint) = remote(configured.unwrap_or(local)).endpoints().unwrap();
            assert_eq!(endpoint.path(), "/profile/Worker/a2a");
            check_card(&card, &endpoint).unwrap();
        }
        assert!(crate::card(local, Some(local)).is_err());
    }

    #[test]
    fn card_cannot_move_credentials_even_to_another_profile_on_the_same_host() {
        let (discovery, endpoint) = remote("https://peer/mercury/profile/worker/")
            .endpoints()
            .unwrap();
        assert_eq!(
            discovery.path(),
            "/mercury/profile/worker/.well-known/agent-card.json"
        );
        let mut card = json!({"name":"worker", "version":"1", "capabilities":{}, "supportedInterfaces":[{
            "url":"https://peer/mercury/profile/worker/a2a", "protocolVersion":"1.0", "protocolBinding":"JSONRPC"
        }]});
        check_card(&card, &endpoint).unwrap();
        for (key, value) in [
            ("protocolBinding", "HTTP+JSON"),
            ("protocolVersion", "0.3"),
            ("tenant", "other"),
        ] {
            let mut wrong = card.clone();
            wrong["supportedInterfaces"][0][key] = json!(value);
            assert!(check_card(&wrong, &endpoint).is_err(), "{key}");
        }
        for url in [
            "https://peer/a2a",
            "https://other/mercury/profile/worker/a2a",
            "https://peer/mercury/profile/worker/a2a?x=1",
        ] {
            card["supportedInterfaces"][0]["url"] = json!(url);
            assert!(check_card(&card, &endpoint).is_err());
        }
    }

    #[test]
    fn token_limit_counts_the_whole_file_before_trimming_line_endings() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("peer.token");
        let full = "a".repeat(4096);
        std::fs::write(&path, &full).unwrap();
        assert_eq!(read_token(&path).unwrap(), full);
        std::fs::write(&path, "aB0-._~+/=\r\n").unwrap();
        assert_eq!(read_token(&path).unwrap(), "aB0-._~+/=");
        for invalid in [
            format!("{full}b"),
            format!("{full}\n"),
            "\r\n".into(),
            "a\nb".into(),
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(
                read_token(&path).unwrap_err().to_string(),
                "invalid A2A credential"
            );
        }
    }

    #[test]
    fn send_and_get_accept_nonnegative_history_but_no_push_callback() {
        let message = json!({"messageId":"m", "role":"ROLE_USER", "parts":[{"text":"hello"}]});
        for length in [0, 1] {
            for (method, params) in [
                (
                    "SendMessage",
                    json!({"message":message, "configuration":{"historyLength":length}}),
                ),
                ("GetTask", json!({"id":"t", "historyLength":length})),
            ] {
                let rpc = request(method, params.clone()).unwrap().unwrap();
                assert_eq!(rpc.method, method);
                assert_eq!(rpc.params, Some(params));
            }
        }
        assert!(request("GetTask", json!({"id":"t", "historyLength":-1})).is_err());
        for config in [
            json!({"historyLength":-1}),
            json!({"historyLength":0, "taskPushNotificationConfig":{"url":"https://example.invalid/callback"}}),
        ] {
            let params = json!({"message":message, "configuration":config});
            assert!(request("SendMessage", params).is_err());
        }
    }

    #[test]
    fn rejects_unknown_fields_and_ambiguous_parts_before_sending() {
        assert!(request("Discover", Value::Null).unwrap().is_none());
        assert!(request("Discover", json!({})).unwrap().is_none());
        assert!(request("Discover", json!({"id":"t"})).is_err());
        assert!(request("ListTasks", json!({})).is_err());
        for method in ["GetTask", "CancelTask"] {
            assert!(request(method, json!({"id":"t", "tenant":"other"})).is_err());
            assert!(request(method, json!({"id":" "})).is_err());
            assert!(request(method, json!({"id":"t", "extra":true})).is_err());
        }
        let params = json!({"message":{
            "messageId":"m", "role":"ROLE_USER", "parts":[{"text":"x"}]
        }});
        for (path, value) in [
            ("/message/messageId", json!(" ")),
            ("/message/role", json!("ROLE_AGENT")),
            ("/message/parts", json!([])),
            ("/message/parts", json!([{"text":"ok"}, {"text":" "}])),
        ] {
            let mut invalid = params.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            assert!(request("SendMessage", invalid).is_err(), "{path}");
        }
        for field in ["tenant", "extra"] {
            let mut invalid = params.clone();
            invalid[field] = json!("other");
            assert!(request("SendMessage", invalid).is_err(), "{field}");
        }
        assert!(request("SendMessage", json!({"message":{
            "messageId":"m", "role":"ROLE_USER", "parts":[{"text":"x", "url":"https://other"}]
        }})).is_err());
    }

    #[test]
    fn send_checks_the_requested_context_in_both_reply_shapes() {
        let mut params = json!({"message":{
            "messageId":"m", "role":"ROLE_USER", "parts":[{"text":"hello"}]
        }});
        let fresh = request("SendMessage", params.clone()).unwrap().unwrap();
        params["message"]["contextId"] = json!("ctx");
        let req = request("SendMessage", params).unwrap().unwrap();
        let answer = |request: &JsonRpcRequest, value| {
            result(request, JsonRpcResponse::success(request.id.clone(), value))
        };
        let task = json!({"id":"t","contextId":"ctx","status":{"state":"TASK_STATE_WORKING"}});
        let message = json!({"messageId":"reply","role":"ROLE_AGENT","parts":[{"text":"hi"}]});
        assert!(answer(&req, json!({"message":message})).is_err());
        assert!(answer(&fresh, json!({"task":task, "message":message})).is_err());
        assert!(answer(&fresh, json!({})).is_err());
        for mut reply in [json!({"task":task}), json!({"message":message})] {
            let key = if reply.get("task").is_some() {
                "task"
            } else {
                "message"
            };
            reply[key]["contextId"] = json!("ctx");
            assert!(answer(&req, reply.clone()).is_ok());
            reply[key]["contextId"] = json!("other");
            assert!(answer(&req, reply.clone()).is_err());
            assert!(answer(&fresh, reply).is_ok());
        }
    }

    #[test]
    fn cancel_requires_the_matching_task_to_be_canceled() {
        let req = request("CancelTask", json!({"id":"t"})).unwrap().unwrap();
        let answer = |state| {
            let task = json!({"id":"t","contextId":"ctx","status":{"state":state}});
            result(&req, JsonRpcResponse::success(req.id.clone(), task))
        };
        assert!(answer(TaskState::Working).is_err());
        assert!(answer(TaskState::Completed).is_err());
        assert!(answer(TaskState::Canceled).is_ok());
    }

    #[test]
    fn rejects_misrouted_replies_and_never_relays_peer_errors_or_credentials() {
        let req = request("GetTask", json!({"id":"t"})).unwrap().unwrap();
        let task =
            json!({"id":"other", "contextId":"ctx", "status":{"state":"TASK_STATE_WORKING"}});
        assert!(result(&req, JsonRpcResponse::success(req.id.clone(), task)).is_err());
        let valid = json!({"id":"t", "contextId":"ctx", "status":{"state":"TASK_STATE_WORKING"}});
        let mut old = JsonRpcResponse::success(req.id.clone(), valid.clone());
        old.jsonrpc = "1.0".into();
        assert!(result(&req, old).is_err());
        assert!(
            result(
                &req,
                JsonRpcResponse::success("other".into(), valid.clone())
            )
            .is_err()
        );
        assert_eq!(
            result(
                &req,
                JsonRpcResponse::success(req.id.clone(), valid.clone())
            )
            .unwrap(),
            valid
        );
        let error = JsonRpcResponse::error(
            req.id.clone(),
            a2a::JsonRpcError {
                code: -32603,
                message: "private detail".into(),
                data: None,
            },
        );
        assert!(!format!("{:#}", result(&req, error).unwrap_err()).contains("private detail"));
    }

    #[test]
    fn public_values_preserve_clean_json_and_reject_reflections_in_keys_and_values() {
        let token = "fixture-only";
        let clean = json!({"metadata":[null, 2, false, {"key":"fixture"}], "messages":["ok"]});
        assert_eq!(public_value(clean.clone(), token).unwrap(), clean);
        for reflected in [
            json!({"metadata":[{"key":"ok"}, {"key":"Bearer fixture-only"}]}),
            json!({"data":{"prefix-fixture-only-suffix":null}}),
            serde_json::from_str(r#"{"parts":["fixture\u002donly"]}"#).unwrap(),
        ] {
            let err = public_value(reflected, token).unwrap_err();
            assert_eq!(err.to_string(), "A2A response contains credentials");
        }
    }

    #[tokio::test]
    async fn discovery_and_task_lookup_use_the_configured_profile_mount() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = remote(&format!("http://{}/worker", listener.local_addr().unwrap()));
        let card = json!(crate::card(&peer.url, None).unwrap());
        let advertised = card.clone();
        let task = json!({"id":"t", "contextId":"ctx", "status":{"state":"TASK_STATE_WORKING"}});
        let saved = task.clone();
        let router = Router::new()
            .route(
                "/worker/.well-known/agent-card.json",
                get(move || async { Json(advertised) }),
            )
            .route(
                "/worker/a2a",
                post(move |Json(rpc): Json<JsonRpcRequest>| async move {
                    assert_eq!(rpc.method, "GetTask");
                    assert_eq!(rpc.params, Some(json!({"id":"t"})));
                    Json(JsonRpcResponse::success(rpc.id, saved))
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("peer.token"), "fixture-only\n").unwrap();
        assert_eq!(
            peer.forward(home.path(), "Discover", Value::Null)
                .await
                .unwrap(),
            card
        );
        assert_eq!(
            peer.forward(home.path(), "GetTask", json!({"id":"t"}))
                .await
                .unwrap(),
            task
        );
        server.abort();
    }

    #[tokio::test]
    async fn refuses_redirects_and_bounds_chunked_discovery() {
        use axum::{Router, body::Body, response::Redirect, routing::get};
        use std::convert::Infallible;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = remote(&format!("http://{}", listener.local_addr().unwrap()));
        // Keep the wire limit independent of the implementation constant.
        const ONE_MIB: usize = 1 << 20;
        fn padded_json(bytes: usize) -> Body {
            Body::from_stream(futures_util::stream::iter([
                Ok::<_, Infallible>(" ".repeat(bytes - 2)),
                Ok("{}".to_owned()),
            ]))
        }
        let router = Router::new()
            .route(
                "/.well-known/agent-card.json",
                get(|| async { Redirect::temporary("/large") }),
            )
            .route("/limit", get(|| async { padded_json(ONE_MIB) }))
            .route("/large", get(|| async { padded_json(ONE_MIB + 1) }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("peer.token"), "private-test-credential\n").unwrap();
        let error = peer
            .forward(home.path(), "Discover", json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "A2A request refused");
        let client = Client::builder().no_proxy().build().unwrap();
        let get_page = |path: &str| client.get(format!("{}{path}", peer.url));
        assert_eq!(
            fetch::<Value>(get_page("/limit"), "test").await.unwrap(),
            json!({})
        );
        let error = fetch::<Value>(get_page("/large"), "test")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "A2A response too large");
        server.abort();
    }

    #[cfg(unix)]
    #[test]
    fn token_must_be_a_regular_file_in_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("actual");
        let link = dir.path().join("peer.token");
        std::fs::write(&token, "private\n").unwrap();
        std::os::unix::fs::symlink(&token, &link).unwrap();
        assert!(read_token(&link).is_err());
        assert!(read_token(dir.path()).is_err());
        std::fs::write(&token, "private\r\nX: injected").unwrap();
        assert!(read_token(&token).is_err());
    }
}
