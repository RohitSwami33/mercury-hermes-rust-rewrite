//! HTTP run routes use the same published and local authorization boundaries.
use mercury_engine::Config;
use mercury_gateway::{Gateway, GatewayConfig};
use reqwest::{Client, Response, StatusCode, header};
use serde_json::{Value, json};
use std::fs;
use tempfile::TempDir;

const HOST: &str = "mercury.example.test";
const ORIGIN: &str = "https://mercury.example.test";
const PASSWORD: &str = "fixture password";

async fn error(response: Response, status: StatusCode, reason: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let body: Value = response.json().await.unwrap();
    assert!(body["error"]["code"].is_number(), "{body}");
    assert!(body["error"]["message"].is_string(), "{body}");
    assert_eq!(body["error"]["data"]["reason"], reason, "{body}");
}

#[tokio::test]
async fn published_auth_and_http_run_error_boundaries() {
    let home = TempDir::new().unwrap();
    fs::write(home.path().join("config.yaml"), format!(
        "webapp:\n  public_url: {ORIGIN}/mercury\ndashboard:\n  basic_auth:\n    username: fixture\n    password: '{PASSWORD}'\n"
    )).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), Config::from_env()))
        .await
        .unwrap();
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let base = gateway.http_url();
    let url = format!("{base}/api/sessions/missing/runs");

    let login = client
        .post(format!("{base}/auth/password-login"))
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .json(&json!({"provider":"basic","username":"fixture","password":PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    // A valid published browser session reaches the owner, which cannot find this session.
    let missing = client
        .get(format!("{url}/missing"))
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    error(missing, StatusCode::NOT_FOUND, "not_found").await;

    let local_token_on_public = client
        .get(format!("{url}/missing"))
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    error(
        local_token_on_public,
        StatusCode::UNAUTHORIZED,
        "unauthenticated",
    )
    .await;

    let foreign_origin = client
        .get(format!("{url}/missing"))
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "https://other.example")
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    error(foreign_origin, StatusCode::FORBIDDEN, "permission_denied").await;

    let missing_auth = client
        .post(&url)
        .json(&json!({"text":"hello","submission_id":"one"}))
        .send()
        .await
        .unwrap();
    error(missing_auth, StatusCode::UNAUTHORIZED, "unauthenticated").await;

    let oversized = client
        .post(&url)
        .bearer_auth(gateway.token())
        .header(header::CONTENT_TYPE, "application/json")
        .body("x".repeat(1024 * 1024 + 1))
        .send()
        .await
        .unwrap();
    error(oversized, StatusCode::PAYLOAD_TOO_LARGE, "body_too_large").await;

    let wrong_type = client
        .post(&url)
        .bearer_auth(gateway.token())
        .header(header::CONTENT_TYPE, "text/plain")
        .body("{}")
        .send()
        .await
        .unwrap();
    error(
        wrong_type,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_media_type",
    )
    .await;

    let malformed = client
        .get(format!("{base}/api/sessions/%FF/runs/missing"))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    error(malformed, StatusCode::BAD_REQUEST, "invalid_params").await;

    gateway.shutdown().await.unwrap();
}
