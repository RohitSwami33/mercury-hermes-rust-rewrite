use axum::{
    Json, Router,
    response::{Sse, sse::Event as SseEvent},
    routing::{get, post},
};
use axum_server::tls_rustls::RustlsConfig;
use futures_util::stream;
use mercury_engine::{CancellationToken, Config, Entry, Session, Status};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    ffi::OsString,
    net::SocketAddr,
    path::Path,
};
use tempfile::tempdir;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct SslCertFileGuard {
    previous: Option<OsString>,
}

impl SslCertFileGuard {
    fn set(value: Option<&Path>) -> Self {
        let previous = std::env::var_os("SSL_CERT_FILE");
        // SAFETY: All tests in this integration binary hold ENV_LOCK while mutating SSL_CERT_FILE.
        unsafe {
            match value {
                Some(path) => std::env::set_var("SSL_CERT_FILE", path),
                None => std::env::remove_var("SSL_CERT_FILE"),
            }
        }
        Self { previous }
    }
}

impl Drop for SslCertFileGuard {
    fn drop(&mut self) {
        // SAFETY: All tests in this integration binary hold ENV_LOCK while mutating SSL_CERT_FILE.
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var("SSL_CERT_FILE", value),
                None => std::env::remove_var("SSL_CERT_FILE"),
            }
        }
    }
}

struct FixtureCa {
    ca_pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl FixtureCa {
    fn new() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let ca_pem = cert.pem();
        let issuer = Issuer::new(params, key);
        Self { ca_pem, issuer }
    }

    fn issue_leaf(&self, sans: Vec<String>) -> (Vec<u8>, Vec<u8>) {
        let leaf_params = CertificateParams::new(sans).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &self.issuer).unwrap();
        (
            leaf_cert.pem().into_bytes(),
            leaf_key.serialize_pem().into_bytes(),
        )
    }
}

async fn start_http_provider() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    async fn models() -> Json<Value> {
        Json(json!({
            "data": [
                { "id": "local-http-model", "name": "Local HTTP Model" }
            ]
        }))
    }

    async fn completions(
        Json(_body): Json<Value>,
    ) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": { "content": "private-ca-ok" },
                "finish_reason": "stop"
            }]
        });
        Sse::new(stream::iter([
            Ok(SseEvent::default().data(chunk.to_string())),
            Ok(SseEvent::default().data("[DONE]")),
        ]))
    }

    let app = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(completions));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, server)
}

async fn start_https_provider(cert_pem: Vec<u8>, key_pem: Vec<u8>) -> (SocketAddr, axum_server::Handle<SocketAddr>) {
    async fn models() -> Json<Value> {
        Json(json!({
            "data": [
                { "id": "private-ca-model", "name": "Private CA Model" }
            ]
        }))
    }

    async fn completions(
        Json(_body): Json<Value>,
    ) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": { "content": "private-ca-ok" },
                "finish_reason": "stop"
            }]
        });
        Sse::new(stream::iter([
            Ok(SseEvent::default().data(chunk.to_string())),
            Ok(SseEvent::default().data("[DONE]")),
        ]))
    }

    let app = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(completions));
    let tls = RustlsConfig::from_pem(cert_pem, key_pem).await.unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = axum_server::Handle::new();
    let server_handle = handle.clone();
    tokio::spawn(async move {
        let _ = axum_server::from_tcp_rustls(listener, tls)
            .unwrap()
            .handle(server_handle)
            .serve(app.into_make_service())
            .await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    (addr, handle)
}

async fn run_inference_turn(config: Config) -> anyhow::Result<Status> {
    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, _rx) = async_channel::unbounded();
    session
        .turn(config, "ping".into(), events, CancellationToken::new())
        .await?;
    let turn = session.history().turns.last().unwrap().clone();
    if turn.status == Status::Complete {
        let replied = turn.entries.iter().any(|entry| {
            matches!(entry, Entry::Assistant { text, .. } if text.contains("private-ca-ok"))
        });
        assert!(replied, "expected assistant reply from fixture CA provider: {turn:?}");
    }
    Ok(turn.status)
}

#[tokio::test]
async fn ssl_cert_file_controls_native_provider_https_and_keeps_hostname_verification() {
    let _lock = ENV_LOCK.lock().await;
    let ca = FixtureCa::new();
    let dir = tempdir().unwrap();
    let ca_path = dir.path().join("fixture-ca.pem");
    std::fs::write(&ca_path, &ca.ca_pem).unwrap();

    // 1. Valid server signed by the fixture CA for 127.0.0.1 / localhost.
    let (good_cert, good_key) = ca.issue_leaf(vec!["127.0.0.1".into(), "localhost".into()]);
    let (good_addr, good_handle) = start_https_provider(good_cert, good_key).await;
    let good_config = Config {
        base_url: format!("https://127.0.0.1:{}/v1", good_addr.port()),
        model: "private-ca-model".into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    };

    // 2. Wrong-hostname server signed by the SAME fixture CA.
    let (wrong_cert, wrong_key) = ca.issue_leaf(vec!["wrong.example.test".into()]);
    let (wrong_addr, wrong_handle) = start_https_provider(wrong_cert, wrong_key).await;
    let wrong_config = Config {
        base_url: format!("https://127.0.0.1:{}/v1", wrong_addr.port()),
        model: "private-ca-model".into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    };

    // Absent SSL_CERT_FILE: untrusted private CA is refused for both discovery and inference.
    {
        let _env = SslCertFileGuard::set(None);
        assert!(
            mercury_engine::models::discover(good_config.clone())
                .await
                .is_err(),
            "private CA should be refused when SSL_CERT_FILE is absent"
        );
        let status = run_inference_turn(good_config.clone()).await.unwrap();
        assert!(
            matches!(status, Status::Failed(_)),
            "inference should fail when SSL_CERT_FILE is absent, got {status:?}"
        );
    }

    // Blank SSL_CERT_FILE: treated as unset (normal default path).
    {
        let _env = SslCertFileGuard::set(Some(Path::new("   ")));
        assert!(
            mercury_engine::models::discover(good_config.clone())
                .await
                .is_err(),
            "blank SSL_CERT_FILE should behave like unset"
        );
    }

    // Configured SSL_CERT_FILE: both discovery and inference succeed against the fixture CA.
    {
        let _env = SslCertFileGuard::set(Some(&ca_path));
        let catalog = mercury_engine::models::discover(good_config.clone())
            .await
            .expect("discovery should trust fixture CA from SSL_CERT_FILE");
        assert!(
            catalog.iter().any(|model| model.id == "private-ca-model"),
            "expected private-ca-model in catalog: {catalog:?}"
        );
        let status = run_inference_turn(good_config.clone()).await.unwrap();
        assert_eq!(status, Status::Complete);

        // Wrong hostname is STILL refused even though the CA is trusted.
        assert!(
            mercury_engine::models::discover(wrong_config.clone())
                .await
                .is_err(),
            "wrong hostname must still be refused when CA is trusted"
        );
        let wrong_status = run_inference_turn(wrong_config.clone()).await.unwrap();
        assert!(
            matches!(wrong_status, Status::Failed(_)),
            "wrong hostname inference must be refused, got {wrong_status:?}"
        );
    }

    // Unreadable SSL_CERT_FILE: clear diagnostic mentioning SSL_CERT_FILE.
    {
        let missing = dir.path().join("does-not-exist.pem");
        let _env = SslCertFileGuard::set(Some(&missing));
        let err = mercury_engine::models::discover(good_config.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("SSL_CERT_FILE"),
            "expected SSL_CERT_FILE in unreadable bundle error, got: {err}"
        );
    }

    // Invalid / empty PEM bundle: clear diagnostic mentioning SSL_CERT_FILE.
    {
        let invalid = dir.path().join("invalid.pem");
        std::fs::write(&invalid, "not a pem certificate").unwrap();
        let _env = SslCertFileGuard::set(Some(&invalid));
        let err = mercury_engine::models::discover(good_config.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("SSL_CERT_FILE"),
            "expected SSL_CERT_FILE in invalid bundle error, got: {err}"
        );
    }

    // Well-formed PEM block containing invalid DER certificate bytes: still preserves SSL_CERT_FILE diagnostic.
    {
        let bad_der = dir.path().join("bad-der.pem");
        std::fs::write(
            &bad_der,
            "-----BEGIN CERTIFICATE-----\nbm90LWEtZGVyLWNlcnRpZmljYXRl\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let _env = SslCertFileGuard::set(Some(&bad_der));
        let err = mercury_engine::models::discover(good_config.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("SSL_CERT_FILE"),
            "expected SSL_CERT_FILE in invalid DER PEM error, got: {err}"
        );
    }

    // Plain-HTTP loopback provider stays usable even when SSL_CERT_FILE points to a nonexistent path.
    {
        let (http_addr, http_server) = start_http_provider().await;
        let http_config = Config {
            base_url: format!("http://127.0.0.1:{}/v1", http_addr.port()),
            model: "local-http-model".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let missing = dir.path().join("missing-for-http.pem");
        let _env = SslCertFileGuard::set(Some(&missing));
        let catalog = mercury_engine::models::discover(http_config.clone())
            .await
            .expect("plain-HTTP loopback discovery must ignore unavailable SSL_CERT_FILE");
        assert!(
            catalog.iter().any(|model| model.id == "local-http-model"),
            "expected local-http-model in catalog: {catalog:?}"
        );
        let status = run_inference_turn(http_config).await.unwrap();
        assert_eq!(status, Status::Complete);
        http_server.abort();
    }

    good_handle.shutdown();
    wrong_handle.shutdown();
}
