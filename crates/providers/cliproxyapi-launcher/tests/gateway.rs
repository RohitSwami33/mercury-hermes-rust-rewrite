#[path = "../../../gateway/tests/support/mod.rs"]
mod support;

use mercury_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::process::{Child, Command};

const BINARY: &str = env!("CARGO_BIN_EXE_mercury-cliproxyapi-gateway");

async fn start_owner(root: &Path) -> (Child, owner::OwnerConnection) {
    let process = Command::new(BINARY)
        .args(["gateway", "run", "--ephemeral-token", "--port", "0", "--data-dir"])
        .arg(root)
        .env("MERCURY_PROVIDER_KIND", "auto")
        .env("MERCURY_BASE_URL", "http://127.0.0.1:1/v1")
        .env("MERCURY_MODEL", "operator-model")
        .env_remove("MERCURY_API_KEY")
        .env_remove("MERCURY_CLIPROXYAPI_SETTINGS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let owner = support::wait_for_owner(root, Duration::from_secs(10)).await;
    (process, owner)
}

async fn invoke(command: &mut Command) -> Output {
    tokio::time::timeout(Duration::from_secs(10), command.kill_on_drop(true).output())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn gateway_environment_overrides_a_preferred_profile_endpoint() {
    mercury_cliproxyapi_plugin::register();
    let profile = TempDir::new().unwrap();
    let root = profile.path();
    std::fs::write(
        root.join("config.yaml"),
        r#"
cliproxyapi:
  instances:
    work: {base_url: 'http://127.0.0.1:2', key_env: MERCURY_CPA_FIXTURE_KEY}
model: {provider: cpa-work, default: saved-model}
"#,
    )
    .unwrap();
    std::fs::write(root.join(".env"), "MERCURY_CPA_FIXTURE_KEY=fixture-client\n").unwrap();
    assert!(
        mercury_engine::models::configured_cliproxyapi(root)
            .iter()
            .any(|entry| entry.preferred && entry.config.model == "saved-model")
    );

    let (mut process, owner) = start_owner(root).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let session = client.request("session.create", json!({})).await.unwrap();
    let info = client
        .request("session.info", json!({"session_id": session["session_id"]}))
        .await
        .unwrap();
    assert_eq!(info["model"], "operator-model");
    client.close();
    owner.stop().await.unwrap();
    assert!(process.wait().await.unwrap().success());
}

#[tokio::test]
async fn gateway_discovery_retries_a_transient_timeout_before_ready() {
    let elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
        .await
        .unwrap_err();
    let mut probes = std::collections::VecDeque::from([
        Ok(None),
        Err(anyhow::Error::new(elapsed).context("Local gateway control deadline exceeded")),
        Ok(Some("ready")),
    ]);
    let mut attempts = 0;
    let owner = support::wait_for_discovery(Duration::from_secs(10), || {
        attempts += 1;
        std::future::ready(probes.pop_front().expect("unexpected discovery retry"))
    })
    .await
    .unwrap();

    assert_eq!(owner, "ready");
    assert_eq!(attempts, 3);
}

#[tokio::test]
async fn gateway_discovery_preserves_a_permanent_error_without_retrying() {
    let mut attempts = 0;
    let error = support::wait_for_discovery(Duration::from_secs(10), || {
        attempts += 1;
        std::future::ready(if attempts == 1 {
            Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid owner response",
            ))
            .context("Could not discover the profile owner"))
        } else {
            Ok(Some("unexpected retry"))
        })
    })
    .await
    .unwrap_err();

    assert_eq!(attempts, 1);
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(error.to_string(), "Could not discover the profile owner");
}

#[tokio::test]
async fn gateway_discovery_deadline_bounds_an_in_flight_probe() {
    let error = support::wait_for_discovery(
        Duration::ZERO,
        std::future::pending::<anyhow::Result<Option<()>>>,
    )
    .await
    .unwrap_err();

    assert!(error.is::<tokio::time::error::Elapsed>());
    assert!(
        error
            .to_string()
            .contains("gateway did not publish a profile endpoint")
    );
}

#[tokio::test]
async fn gateway_reports_missing_session_as_structured_rpc_error() {
    let profile = TempDir::new().unwrap();
    let root = profile.path();
    let (mut process, owner) = start_owner(root).await;
    let missing = invoke(
        Command::new(BINARY)
            .args(["gateway", "admin", "--data-dir"])
            .arg(root)
            .args([
                "sessions",
                "get",
                "--params",
                r#"{"session_id":"01234567-89ab-cdef-0123-456789abcdef"}"#,
            ]),
    )
    .await;

    owner.stop().await.unwrap();
    assert!(process.wait().await.unwrap().success());
    assert!(!missing.status.success(), "missing session unexpectedly succeeded");
    assert!(missing.stdout.is_empty());
    let report: Value = serde_json::from_slice(&missing.stderr).unwrap_or_else(|error| {
        panic!("{error}: {}", String::from_utf8_lossy(&missing.stderr))
    });
    assert_eq!(report["error"]["stage"], "rpc");
    assert_eq!(report["error"]["code"], 4004);
    assert_eq!(report["error"]["data"]["reason"], "not_found");
}

#[tokio::test]
async fn gateway_reports_invalid_port_on_startup() {
    let invalid = invoke(Command::new(BINARY).args(["gateway", "run", "--port", "invalid"])).await;
    assert!(!invalid.status.success());
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.contains("Invalid port"), "{stderr}");
}
