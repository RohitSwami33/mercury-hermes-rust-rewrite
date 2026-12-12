mod support;

use mercury_gateway::client::{ClientOptions, GatewayClient};
use reqwest::StatusCode;
use serde_json::json;
use std::{
    fs,
    net::{IpAddr, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};
use tempfile::TempDir;

const TOKEN: &str = "remote-integration-token-0123456789";

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    command
        .args([
            "gateway",
            "run",
            "--ephemeral-token",
            "--port",
            "0",
            "--data-dir",
        ])
        .arg(root)
        .env("MERCURY_BASE_URL", "http://127.0.0.1:1/v1")
        .env("MERCURY_MODEL", "remote-test")
        .env_remove("MERCURY_API_KEY")
        .env_remove("MERCURY_GATEWAY_SERVER_TOKEN")
        .env_remove("MERCURY_DASHBOARD_PUBLIC_URL")
        .env_remove("MERCURY_DASHBOARD_SESSION_TOKEN")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_USERNAME")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn remote_command(root: &Path, cert: &Path, key: &Path) -> Command {
    let mut command = command(root);
    command
        .args(["--host", "0.0.0.0", "--allow-remote", "--tls-cert"])
        .arg(cert)
        .arg("--tls-key")
        .arg(key);
    command
}

fn tls_material(home: &Path, ip: IpAddr) -> (PathBuf, PathBuf) {
    let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
        ip.to_string(),
        "127.0.0.1".into(),
        "localhost".into(),
    ])
    .unwrap();
    let cert_path = home.join("tls-cert.pem");
    let key_path = home.join("tls-key.pem");
    fs::write(&cert_path, cert.pem()).unwrap();
    fs::write(&key_path, signing_key.serialize_pem()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    (cert_path, key_path)
}

fn http(ca: &Path) -> reqwest::Client {
    let cert = reqwest::Certificate::from_pem(&fs::read(ca).unwrap()).unwrap();
    reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(cert)
        .build()
        .unwrap()
}

fn client(ca: &Path) -> GatewayClient {
    GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        tls_ca: Some(ca.to_owned()),
        ..ClientOptions::default()
    })
}

fn failed(command: &mut Command, expected: &str) -> Output {
    let output = command.output().unwrap();
    assert!(!output.status.success(), "gateway unexpectedly started");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains(expected),
        "expected {expected:?} in stderr, got: {stderr}"
    );
    output
}

/// Pick a non-loopback local address without sending traffic. CI hosts
/// without a LAN address skip the real peer tests.
fn local_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("198.51.100.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback()).then_some(ip)
}

fn port(origin: &str) -> u16 {
    origin.rsplit_once(':').unwrap().1.parse().unwrap()
}

fn authority(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V6(ip) => format!("[{ip}]:{port}"),
        IpAddr::V4(ip) => format!("{ip}:{port}"),
    }
}

#[test]
fn client_prefers_flags_and_rejects_invalid_canonical_settings() {
    use mercury_engine::environment::legacy;
    let url = "MERCURY_GATEWAY_URL";
    let token = "MERCURY_GATEWAY_TOKEN";
    let dashboard = "MERCURY_DASHBOARD_SESSION_TOKEN";
    let mut client = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    client.arg("client")
        .env_remove(dashboard)
        .env_remove(legacy(dashboard).unwrap())
        .env(legacy(url).unwrap(), "http://127.0.0.1:1")
        .env(url, " ")
        .env(legacy(token).unwrap(), TOKEN)
        .env(token, " ");
    failed(&mut client, "mercury_gateway_url must not be empty");
    client.env_remove(url);
    failed(&mut client, "mercury_gateway_token must not be empty");
    let root = TempDir::new().unwrap();
    client.env(url, " ").args(["--url", "http://127.0.0.1:1", "--token-file"])
        .arg(root.path().join("absent"));
    failed(&mut client, "could not read gateway token file");
}

#[test]
fn malformed_provider_setting_never_falls_back_to_the_legacy_value() {
    let home = TempDir::new().unwrap();
    let (cert, key) = tls_material(home.path(), IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let key_name = "MERCURY_BASE_URL";
    failed(
        remote_command(home.path(), &cert, &key)
            .env(mercury_engine::environment::legacy(key_name).unwrap(), "http://127.0.0.1:1")
            .env(key_name, "invalid"),
        "invalid mercury_base_url",
    );
}

#[test]
fn a_non_loopback_host_requires_allow_remote() {
    let home = TempDir::new().unwrap();
    failed(
        command(home.path()).args(["--host", "0.0.0.0"]),
        "allow-remote",
    );
}

#[test]
fn remote_mode_requires_tls() {
    let home = TempDir::new().unwrap();
    failed(
        command(home.path()).args(["--host", "0.0.0.0", "--allow-remote"]),
        "tls",
    );
}

#[test]
fn remote_mode_requires_a_remote_credential() {
    let home = TempDir::new().unwrap();
    let (cert, key) = tls_material(home.path(), IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    failed(
        &mut remote_command(home.path(), &cert, &key),
        "remote mode requires",
    );
}

#[test]
fn remote_mode_rejects_a_short_deployment_token() {
    let home = TempDir::new().unwrap();
    let (cert, key) = tls_material(home.path(), IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    failed(
        remote_command(home.path(), &cert, &key)
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", "short-token"),
        "32-512",
    );
}

#[test]
fn local_mode_rejects_a_short_deployment_token() {
    let home = TempDir::new().unwrap();
    failed(
        command(home.path()).env("MERCURY_DASHBOARD_SESSION_TOKEN", "short-token"),
        "32-512",
    );
}

#[tokio::test]
async fn remote_mode_serves_loopback_owners_and_keeps_the_local_token_local() {
    let home = TempDir::new().unwrap();
    let ip = local_address().unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let (cert, key) = tls_material(home.path(), ip);
    let _process = Process(
        remote_command(home.path(), &cert, &key)
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", TOKEN)
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    // The wildcard listener still advertises loopback to the local control plane.
    assert!(
        owner.origin.starts_with("https://127.0.0.1:")
            || owner.origin.starts_with("https://[::1]:"),
        "{}",
        owner.origin
    );
    let client = http(&cert);
    let local_token = owner.local_token().await.unwrap();

    let profile = client
        .get(format!("{}/api/profiles", owner.origin))
        .bearer_auth(&local_token)
        .send()
        .await
        .unwrap();
    assert_eq!(profile.status(), StatusCode::OK);

    // The deployment token is not a local owner credential.
    let deployment = client
        .get(format!("{}/api/profiles", owner.origin))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(deployment.status(), StatusCode::UNAUTHORIZED);

    let health = client
        .get(format!("{}/health", owner.origin))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    owner.stop().await.unwrap();
}

#[tokio::test]
async fn remote_mode_authenticates_remote_peers_with_the_deployment_token() {
    let Some(ip) = local_address() else {
        return;
    };

    let home = TempDir::new().unwrap();
    let (cert, key) = tls_material(home.path(), ip);
    let _process = Process(
        remote_command(home.path(), &cert, &key)
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", TOKEN)
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let remote = format!("https://{}", authority(ip, port(&owner.origin)));
    let client = http(&cert);

    let anonymous = client
        .get(format!("{remote}/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let local_token = owner.local_token().await.unwrap();
    let owner_token = client
        .get(format!("{remote}/api/profiles"))
        .bearer_auth(&local_token)
        .send()
        .await
        .unwrap();
    assert_eq!(owner_token.status(), StatusCode::UNAUTHORIZED);

    let accepted = client
        .get(format!("{remote}/api/profiles"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let profiles: serde_json::Value = accepted.json().await.unwrap();
    assert!(profiles.is_object() || profiles.is_array(), "{profiles}");

    let health = client
        .get(format!("{remote}/health"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let anonymous_health = client.get(format!("{remote}/health")).send().await.unwrap();
    assert_eq!(anonymous_health.status(), StatusCode::UNAUTHORIZED);

    // A browser Origin must match the authority it addressed.
    let cross_origin = client
        .get(format!("{remote}/api/profiles"))
        .header("origin", "https://evil.example")
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);
    let same_origin = client
        .get(format!("{remote}/api/profiles"))
        .header("origin", &remote)
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(same_origin.status(), StatusCode::OK);

    owner.stop().await.unwrap();
}

#[tokio::test]
async fn a_probed_certificate_can_be_pinned_and_a_changed_pin_is_refused() {
    let Some(ip) = local_address() else {
        return;
    };
    let home = TempDir::new().unwrap();
    let (cert, key) = tls_material(home.path(), ip);
    let _process = Process(
        remote_command(home.path(), &cert, &key)
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", TOKEN)
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let remote = format!("https://{}", authority(ip, port(&owner.origin)));

    // Trust on first use: the same handshake the desktop prompt uses.
    let certificate = mercury_gateway::client::probe_tls(&remote).await.unwrap();
    assert_eq!(certificate.fingerprint.len(), 64);
    let pinned = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        tls_pin: Some(certificate.der),
        ..ClientOptions::default()
    });
    pinned.connect_remote(&remote, TOKEN).await.unwrap();
    let reply = pinned.request("rpc.discover", json!({})).await.unwrap();
    assert_eq!(reply["implementation"], "mercury");
    pinned.close();

    // A different pin cannot silently accept another certificate.
    let wrong = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        tls_pin: Some(vec![0; 64]),
        ..ClientOptions::default()
    });
    assert!(wrong.connect_remote(&remote, TOKEN).await.is_err());

    // The CLI accepts the probed certificate without a CA file.
    let output = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["client", "--url", &remote, "--accept-cert", "--method", "rpc.discover"])
        .env("MERCURY_DASHBOARD_SESSION_TOKEN", TOKEN)
        .env_remove("MERCURY_GATEWAY_URL")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("presented certificate SHA-256"));
    assert!(stdout.contains("mercury"));
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn remote_client_uses_the_deployment_token_and_requires_https() {
    let Some(ip) = local_address() else {
        return;
    };
    let home = TempDir::new().unwrap();
    let (cert, key) = tls_material(home.path(), ip);
    let _process = Process(
        remote_command(home.path(), &cert, &key)
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", TOKEN)
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let plain = format!("http://{}", authority(ip, port(&owner.origin)));
    let remote = format!("https://{}", authority(ip, port(&owner.origin)));

    // Plain HTTP to a non-loopback peer is refused before any credential is sent.
    let remote_client = client(&cert);
    assert!(remote_client.connect_remote(&plain, TOKEN).await.is_err());
    remote_client.connect_remote(&remote, TOKEN).await.unwrap();
    let reply = remote_client
        .request("rpc.discover", json!({}))
        .await
        .unwrap();
    assert_eq!(reply["implementation"], "mercury");
    assert!(
        reply["methods"]
            .as_array()
            .is_some_and(|methods| methods.iter().any(|method| method == "session.list"))
    );
    remote_client.close();

    // The owner token is not a remote credential.
    let wrong = client(&cert);
    assert!(
        wrong
            .connect_remote(&remote, &owner.local_token().await.unwrap())
            .await
            .is_err()
    );

    let output = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["client", "--url", &remote, "--tls-ca"])
        .arg(&cert)
        .args(["--method", "rpc.discover"])
        .env("MERCURY_DASHBOARD_SESSION_TOKEN", TOKEN)
        .env_remove("MERCURY_GATEWAY_URL")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cli["implementation"], "mercury");

    // Without the private CA, the self-signed certificate is rejected.
    let untrusted = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["client", "--url", &remote, "--method", "rpc.discover"])
        .env("MERCURY_DASHBOARD_SESSION_TOKEN", TOKEN)
        .env_remove("MERCURY_GATEWAY_URL")
        .output()
        .unwrap();
    assert!(!untrusted.status.success());
    let stderr = String::from_utf8_lossy(&untrusted.stderr).to_ascii_lowercase();
    assert!(
        stderr.contains("not trusted") || stderr.contains("could not connect"),
        "{}",
        String::from_utf8_lossy(&untrusted.stderr)
    );

    owner.stop().await.unwrap();
}
