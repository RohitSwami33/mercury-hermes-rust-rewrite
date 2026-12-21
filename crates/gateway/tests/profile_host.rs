use axum::{Json, Router, body::Body, http::header, response::Response, routing::post};
use mercury_engine::Config;
use mercury_gateway::{
    Gateway, GatewayConfig, GatewayHost, SessionGrant, SessionOperation,
    client::{ClientMessage, ClientOptions, GatewayClient},
    owner::{self, OwnerConnection},
};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{net::SocketAddr, path::Path, time::Duration};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue},
};

struct LocalModel {
    base_url: String,
    task: JoinHandle<()>,
}

impl LocalModel {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            async fn complete(Json(_request): Json<Value>) -> Response {
                // Hold the request open long enough for the control fixture to interrupt it.
                tokio::time::sleep(Duration::from_secs(8)).await;
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"fixture reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    ))
                    .unwrap()
            }
            axum::serve(
                listener,
                Router::new().route("/v1/chat/completions", post(complete)),
            )
            .await
            .unwrap();
        });
        Self {
            base_url: format!("http://{address}/v1"),
            task,
        }
    }

    fn config(&self) -> Config {
        Config {
            base_url: self.base_url.clone(),
            model: "profile-host-fixture".into(),
            api_key: String::new(),
            kind: mercury_engine::ProviderKind::Auto,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        }
    }
}

impl Drop for LocalModel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn grant(actor: &str, sessions: &[&str], operations: &[SessionOperation]) -> SessionGrant {
    SessionGrant {
        actor: actor.into(),
        sessions: sessions
            .iter()
            .map(|session| (*session).to_owned())
            .collect(),
        operations: operations.iter().cloned().collect(),
    }
}

fn config(home: &Path, model: &LocalModel) -> GatewayConfig {
    GatewayConfig::new(home, model.config())
}

async fn create_session(owner: &OwnerConnection, title: &str) -> (GatewayClient, String) {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let result = client
        .request("session.create", json!({"title":title,"source":"gui"}))
        .await
        .unwrap();
    (client, result["session_id"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn shared_host_rotates_and_revokes_only_the_routed_profiles_key() {
    use mercury_engine::credentials::EndpointStore;

    let sandbox = TempDir::new().unwrap();
    let registry = Library::open(sandbox.path().join("data")).unwrap();
    let model = LocalModel::start().await;
    let mount = |name: &str, key: &str| {
        let home = registry.create_profile(name).unwrap().path;
        let vault = EndpointStore::open(&home.join("providers")).unwrap();
        let mut provider = model.config();
        provider.api_key = key.into();
        vault.save(Some("active"), "Shared", &provider).unwrap();
        provider.api_key = "override-fixture".into();
        (home, vault, provider)
    };
    let (alpha, first, fallback) = mount("alpha", "alpha-fixture");
    let (beta, second, other) = mount("beta", "beta-fixture");
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let one = host.start_profile(GatewayConfig::new(&alpha, fallback.clone())).await.unwrap();
    let two = host.start_profile(GatewayConfig::new(&beta, other)).await.unwrap();
    assert_eq!(one.origin, two.origin);
    let a = GatewayClient::new(ClientOptions::default());
    let b = GatewayClient::new(ClientOptions::default());
    one.connect(&a).await.unwrap();
    two.connect(&b).await.unwrap();
    for client in [&a, &b] {
        let shown = client.request("provider.get", json!({})).await.unwrap();
        assert_eq!(shown["source"], "profile");
        assert_eq!(shown["has_key"], true);
        for key in ["alpha-fixture", "beta-fixture", "override-fixture"] {
            assert!(!shown.to_string().contains(key));
        }
    }
    let response = a.request("model.save_key", json!({
        "slug": "current", "api_key": "rotated-fixture"
    })).await.unwrap();
    assert!(!response.to_string().contains("rotated-fixture"));
    assert!(first.config("active").unwrap().api_key == "rotated-fixture");
    assert!(second.config("active").unwrap().api_key == "beta-fixture");
    a.request("model.disconnect", json!({"slug": "current"})).await.unwrap();
    assert!(first.config("active").unwrap().api_key.is_empty());
    a.close();
    assert!(host.stop_profile(&alpha).await.unwrap());
    let reopened = host.start_profile(GatewayConfig::new(&alpha, fallback)).await.unwrap();
    let fresh = GatewayClient::new(ClientOptions::default());
    reopened.connect(&fresh).await.unwrap();
    let shown = fresh.request("provider.get", json!({})).await.unwrap();
    assert_eq!(shown["source"], "profile");
    assert_eq!(shown["has_key"], false);
    assert_eq!(b.request("provider.get", json!({})).await.unwrap()["has_key"], true);
    assert!(second.config("active").unwrap().api_key == "beta-fixture");
    fresh.close();
    b.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_host_keeps_profile_routes_data_and_lifecycle_scoped() {
    let sandbox = TempDir::new().unwrap();
    let registry = Library::open(sandbox.path().join("data")).unwrap();
    let alpha_home = registry.create_profile("alpha").unwrap().path;
    let beta_home = registry.create_profile("beta").unwrap().path;
    let failure_home = registry.create_profile("failure").unwrap().path;
    let model = LocalModel::start().await;

    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let alpha = host
        .start_profile(config(&alpha_home, &model))
        .await
        .unwrap();
    let beta = host
        .start_profile(config(&beta_home, &model))
        .await
        .unwrap();

    // Owner discovery resolves each profile to the same listener, with a distinct mount.
    assert_eq!(alpha.origin, beta.origin);
    assert_ne!(alpha.api_base_url(), beta.api_base_url());
    let found_alpha = owner::discover(&alpha_home).await.unwrap().unwrap();
    let found_beta = owner::discover(&beta_home).await.unwrap().unwrap();
    assert_eq!(found_alpha.origin, alpha.origin);
    assert_eq!(found_alpha.api_base_url(), alpha.api_base_url());
    assert_eq!(found_beta.origin, beta.origin);
    assert_eq!(found_beta.api_base_url(), beta.api_base_url());

    let (alpha_private, alpha_session) = create_session(&alpha, "alpha sentinel").await;
    let (_, alpha_other_session) = create_session(&alpha, "alpha other sentinel").await;
    let (beta_private, beta_session) = create_session(&beta, "beta sentinel").await;
    assert_ne!(alpha_session, alpha_other_session);
    assert_ne!(alpha_session, beta_session);
    let alpha_id = owner::profile_id(&alpha_home).unwrap();
    let beta_id = owner::profile_id(&beta_home).unwrap();
    let alpha_description = alpha_private
        .request("runtime.describe", json!({}))
        .await
        .unwrap();
    let beta_description = beta_private
        .request("runtime.describe", json!({}))
        .await
        .unwrap();
    assert_eq!(alpha_description["profile_id"], alpha_id);
    assert_eq!(beta_description["profile_id"], beta_id);
    assert!(
        alpha
            .connect_scoped(
                &alpha_private,
                grant("reuse-denied", &[&alpha_session], &[SessionOperation::Read]),
            )
            .await
            .is_err()
    );
    assert!(beta.connect(&alpha_private).await.is_err());
    assert_eq!(
        alpha_private
            .request("runtime.describe", json!({}))
            .await
            .unwrap()["profile_id"],
        alpha_id,
        "failed cross-profile reconnects must preserve the original connection"
    );
    let hosted_profiles = alpha_private
        .request("profiles.list", json!({}))
        .await
        .unwrap();
    let profiles = hosted_profiles["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0]["name"], "alpha");
    assert_eq!(
        alpha_private
            .request("profiles.describe", json!({"name":"beta"}))
            .await
            .unwrap_err()
            .reason(),
        Some("permission_denied")
    );
    assert_eq!(
        alpha_private
            .request("profiles.create", json!({"name":"hosted-sibling"}))
            .await
            .unwrap_err()
            .reason(),
        Some("permission_denied")
    );

    // The HTTP API accepts the token for its own mounted profile and rejects cross-profile use.
    let http = reqwest::Client::new();
    let alpha_http = http
        .get(format!("{}/api/sessions", alpha.api_base_url()))
        .query(&[("profile", alpha_id.as_str())])
        .bearer_auth(alpha.local_token().await.unwrap())
        .send()
        .await
        .unwrap();
    assert!(alpha_http.status().is_success());
    let alpha_rows: Value = alpha_http.json().await.unwrap();
    assert!(alpha_rows.to_string().contains(&alpha_session));
    let cross_profile_http = http
        .get(format!("{}/api/sessions", alpha.api_base_url()))
        .query(&[("profile", beta_id.as_str())])
        .bearer_auth(alpha.local_token().await.unwrap())
        .send()
        .await
        .unwrap();
    assert!(!cross_profile_http.status().is_success());
    let wrong_profile_token = http
        .get(format!("{}/api/sessions", beta.api_base_url()))
        .query(&[("profile", beta_id.as_str())])
        .bearer_auth(alpha.local_token().await.unwrap())
        .send()
        .await
        .unwrap();
    assert!(!wrong_profile_token.status().is_success());

    let read = grant(
        "alpha-reader",
        &[&alpha_session],
        &[SessionOperation::Discover, SessionOperation::Read],
    );
    let reader = GatewayClient::new(ClientOptions::default());
    alpha.connect_scoped(&reader, read.clone()).await.unwrap();
    let discovery = reader.request("rpc.discover", json!({})).await.unwrap();
    let methods = discovery["methods"].as_array().unwrap();
    assert!(methods.contains(&json!("rpc.discover")));
    assert!(methods.contains(&json!("session.info")));
    assert!(!methods.contains(&json!("prompt.submit")));
    assert!(!methods.contains(&json!("session.interrupt")));
    assert!(
        reader
            .request("session.info", json!({"session_id":alpha_session}))
            .await
            .is_ok()
    );
    assert!(
        reader
            .request("session.info", json!({"session_id":alpha_other_session}))
            .await
            .is_err()
    );
    assert!(
        reader
            .request("session.info", json!({"session_id":beta_session}))
            .await
            .is_err()
    );
    let listed = reader
        .request("session.list", json!({"scope":"stored"}))
        .await
        .unwrap();
    let listed_ids: Vec<_> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["session_id"].as_str().or_else(|| row["id"].as_str()))
        .collect();
    assert_eq!(listed_ids, vec![alpha_session.as_str()]);
    assert!(reader.request("prompt.submit", json!({"session_id":alpha_session,"submission_id":"reader-denied","text":"no write"})).await.is_err());
    assert!(
        reader
            .request(
                "session.interrupt",
                json!({"session_id":alpha_session,"execution_generation":0})
            )
            .await
            .is_err()
    );

    // A native ticket scoped to alpha cannot be redeemed through beta's mount. The failed
    // cross-route upgrade must not burn the ticket for its intended alpha route.
    let ticket = alpha.mint_scoped(read).await.unwrap();
    let wrong_route =
        format!("{}/api/ws?native_dial=1", beta.api_base_url()).replacen("http://", "ws://", 1);
    let mut request = wrong_route.into_client_request().unwrap();
    request.headers_mut().insert(
        "sec-websocket-protocol",
        HeaderValue::from_str(&format!(
            "hermes-gateway-v1, hermes-gateway-ticket.{}",
            ticket.ticket()
        ))
        .unwrap(),
    );
    assert!(connect_async(request).await.is_err());
    let ticket_client = GatewayClient::new(ClientOptions::default());
    ticket.connect(&ticket_client).await.unwrap();
    assert!(
        ticket_client
            .request("session.info", json!({"session_id":alpha_session}))
            .await
            .is_ok()
    );

    // Submit is permitted only for its named session, and does not attach the send-only client.
    let sender = "alpha-sender";
    let submitter = GatewayClient::new(ClientOptions::default());
    let mut submit_events = submitter.subscribe();
    alpha
        .connect_scoped(
            &submitter,
            grant(sender, &[&alpha_session], &[SessionOperation::Submit]),
        )
        .await
        .unwrap();
    while submit_events.try_recv().is_ok() {}
    let admission = submitter
        .request(
            "prompt.submit",
            json!({"session_id":alpha_session,"submission_id":"authorized-submit","text":"answer from the local fixture"}),
        )
        .await
        .unwrap();
    assert!(admission["admission_id"].as_str().is_some());
    assert!(submitter
        .request(
            "prompt.submit",
            json!({"session_id":beta_session,"submission_id":"cross-submit","text":"must stay in alpha"}),
        )
        .await
        .is_err());
    tokio::time::sleep(Duration::from_millis(100)).await;
    loop {
        match submit_events.try_recv() {
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Ok(ClientMessage::State(_)) => {}
            Ok(ClientMessage::Event(event)) => {
                assert_ne!(
                    event["session_id"], alpha_session,
                    "send-only actor received an event for its session: {event}"
                );
                assert_ne!(
                    event["type"], "message.delta",
                    "send-only actor received a message delta: {event}"
                );
                assert_ne!(
                    event["type"], "message.complete",
                    "send-only actor received a completion event: {event}"
                );
            }
            other => panic!("unexpected notification to send-only actor: {other:?}"),
        }
    }

    // Control is granted separately, but stays bound to the actor that submitted the turn.
    let control = |actor: &str| grant(actor, &[&alpha_session], &[SessionOperation::Control]);
    let other_controller = GatewayClient::new(ClientOptions::default());
    alpha
        .connect_scoped(&other_controller, control("alpha-controller"))
        .await
        .unwrap();
    let controller = GatewayClient::new(ClientOptions::default());
    alpha
        .connect_scoped(&controller, control(sender))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let status = reader
            .request("session.status", json!({"session_id":alpha_session}))
            .await
            .unwrap();
        if status["output"] == "Running" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fixture model request did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let interrupt = json!({
        "session_id": alpha_session,
        "execution_generation": admission["execution_generation"]
    });
    for denied in [&submitter, &other_controller] {
        let error = denied
            .request("session.interrupt", interrupt.clone())
            .await
            .unwrap_err();
        assert_eq!(error.reason(), Some("permission_denied"), "{error}");
    }
    assert_eq!(
        reader
            .request("session.status", json!({"session_id":alpha_session}))
            .await
            .unwrap()["output"],
        "Running"
    );
    let interrupted = controller
        .request("session.interrupt", interrupt)
        .await
        .unwrap();
    assert_eq!(interrupted["ref"]["session_id"], alpha_session);
    assert_eq!(
        interrupted["execution_generation"],
        admission["execution_generation"]
    );

    // A third profile's startup error releases its lock and leaves both ready profiles usable.
    let mut invalid = config(&failure_home, &model);
    invalid.token = "not-a-valid-token".into();
    assert!(host.start_profile(invalid).await.is_err());
    let standalone = Gateway::start(config(&failure_home, &model)).await.unwrap();
    standalone.shutdown().await.unwrap();
    assert_eq!(
        alpha_private
            .request("runtime.describe", json!({}))
            .await
            .unwrap()["profile_id"],
        alpha_id
    );
    assert_eq!(
        beta_private
            .request("runtime.describe", json!({}))
            .await
            .unwrap()["profile_id"],
        beta_id
    );

    // A lexical alias resolves to the same canonical profile and cannot start a second owner.
    let alpha_alias = alpha_home.join("..").join("alpha");
    assert!(Gateway::start(config(&alpha_alias, &model)).await.is_err());
    let old_mount = alpha.api_base_url();
    let old_instance = alpha.instance_id().to_owned();
    let old_token = alpha.local_token().await.unwrap();

    // Stopping alpha removes its old mount and lock, while beta remains ready.
    assert!(host.stop_profile(&alpha_home).await.unwrap());
    assert!(!host.stop_profile(&failure_home).await.unwrap());
    let old_health = http
        .get(format!("{old_mount}/health"))
        .bearer_auth(old_token)
        .send()
        .await
        .unwrap();
    assert_eq!(old_health.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        beta_private
            .request("runtime.describe", json!({}))
            .await
            .unwrap()["profile_id"],
        beta_id
    );
    let beta_reader = GatewayClient::new(ClientOptions::default());
    beta.connect_scoped(
        &beta_reader,
        grant(
            "beta-reader",
            &[&beta_session],
            &[SessionOperation::Discover, SessionOperation::Read],
        ),
    )
    .await
    .unwrap();
    assert!(
        beta_reader
            .request("session.info", json!({"session_id":beta_session}))
            .await
            .is_ok()
    );

    // Reopen through the noncanonical path: it resolves to the same profile and stored session,
    // but receives a new authority instance and a fresh mount.
    let reopened_alpha = host
        .start_profile(config(&alpha_alias, &model))
        .await
        .unwrap();
    assert_ne!(reopened_alpha.api_base_url(), old_mount);
    assert_ne!(reopened_alpha.instance_id(), old_instance.as_str());
    let reopened_client = GatewayClient::new(ClientOptions::default());
    reopened_alpha.connect(&reopened_client).await.unwrap();
    let reopened_identity = reopened_client
        .request("runtime.describe", json!({}))
        .await
        .unwrap();
    assert_eq!(reopened_identity["profile_id"], alpha_id);
    assert!(
        reopened_client
            .request("session.info", json!({"session_id":alpha_session}))
            .await
            .is_ok()
    );
    assert_eq!(
        beta_private
            .request("runtime.describe", json!({}))
            .await
            .unwrap()["profile_id"],
        beta_id
    );

    for client in [
        alpha_private,
        beta_private,
        reader,
        ticket_client,
        submitter,
        other_controller,
        controller,
        beta_reader,
        reopened_client,
    ] {
        client.close();
    }
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn dropping_startup_releases_the_profile_reservation() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("abandoned");
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();

    let mut startup = Box::pin(host.start_profile(config(&home, &model)));
    assert!(futures_util::poll!(startup.as_mut()).is_pending());
    drop(startup);

    let reopened = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match host.start_profile(config(&home, &model)).await {
                Ok(owner) => break owner,
                Err(error) if error.to_string() == "Gateway host already manages this profile" => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("profile startup failed: {error:#}"),
            }
        }
    })
    .await
    .expect("abandoned startup retained the profile reservation");
    assert_eq!(reopened.origin, format!("http://{}", host.address()));
    host.shutdown().await.unwrap();
}
