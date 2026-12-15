use mercury_gateway::owner::discover;
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{sleep, timeout};

fn desktop(profile: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury"));
    command
        .arg("gateway")
        .env("MERCURY_LANGUAGE", "en")
        .env("HERMES_HOME", profile)
        .env("MERCURY_DATA_DIR", profile)
        .env("MERCURY_BASE_URL", "http://127.0.0.1:1/v1")
        .env("MERCURY_MODEL", "local-control-fixture")
        .env_remove("MERCURY_API_KEY");
    command
}

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn desktop_binary_can_inspect_and_drain_a_windowless_profile_owner() {
    let profile = tempfile::Builder::new()
        .prefix("Mercury local profile ")
        .tempdir()
        .unwrap();
    let root = profile.path();
    let mut owner = Gateway(
        desktop(root)
            .args(["run", "--ephemeral-token", "--port", "0", "--data-dir"])
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    timeout(Duration::from_secs(20), async {
        while discover(root).await.unwrap().is_none() {
            assert!(owner.0.try_wait().unwrap().is_none(), "the owner exited");
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("the profile owner never started");

    let invoke = |subcommand: &str| {
        let result = desktop(root)
            .args([subcommand, "--data-dir"])
            .arg(root)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{subcommand}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    let status: serde_json::Value = serde_json::from_slice(&invoke("status")).unwrap();
    assert!(matches!(
        status["state"].as_str(),
        Some("ready" | "degraded")
    ));

    let drained = invoke("drain");
    assert!(String::from_utf8_lossy(&drained).contains("Gateway stopped and released the profile"));
    assert!(discover(root).await.unwrap().is_none());
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = owner.0.try_wait().unwrap() {
                assert!(status.success(), "the owner exited with {status}");
                break;
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("the profile owner did not exit after drain");
}
