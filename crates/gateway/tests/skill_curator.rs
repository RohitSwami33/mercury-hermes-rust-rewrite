mod support;

use mercury_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{Instant, sleep};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn launch(root: &Path) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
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
            .env("MERCURY_MODEL", "curator-test")
            .env_remove("MERCURY_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
async fn connect(root: &Path) -> (owner::OwnerConnection, GatewayClient) {
    let owner = support::wait_for_owner(root, Duration::from_secs(10)).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    (owner, client)
}
fn cli(root: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["gateway", "skills"])
        .args(args)
        .arg("--data-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn private_curator_policy_pause_restart_and_background_pass() {
    let home = tempfile::tempdir().unwrap();
    let mut gateway = launch(home.path());
    let (owner, client) = connect(home.path()).await;
    let policy = json!({"idle_seconds":1,"interval_seconds":1,"stale_days":14,"archive_days":30});
    client
        .request("skill.curator.configure", json!({"policy":policy}))
        .await
        .unwrap();
    client
        .request("skill.curator.pause", json!({}))
        .await
        .unwrap();
    let status = client
        .request("skill.curator.status", json!({}))
        .await
        .unwrap();
    assert_eq!(status["paused"], true);
    assert_eq!(status["policy"], policy);
    client.close();
    owner.stop().await.unwrap();
    gateway.0.wait().unwrap();
    drop(gateway);

    let _gateway = launch(home.path());
    let (owner, client) = connect(home.path()).await;
    let status = client
        .request("skill.curator.status", json!({}))
        .await
        .unwrap();
    assert_eq!(status["paused"], true);
    assert_eq!(status["policy"], policy);
    let before = status["last_run_ms"].as_u64();
    sleep(Duration::from_secs(3)).await;
    let paused = client
        .request("skill.curator.status", json!({}))
        .await
        .unwrap();
    assert_eq!(paused["last_run_ms"].as_u64(), before);
    let resumed = cli(home.path(), &["curator", "resume"]);
    assert_eq!(resumed["paused"], false);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = client
            .request("skill.curator.status", json!({}))
            .await
            .unwrap();
        if status["last_run_ms"]
            .as_u64()
            .is_some_and(|run| Some(run) > before)
        {
            assert!(status["next_run_ms"].as_u64().is_some());
            break;
        }
        assert!(Instant::now() < deadline, "curator did not run: {status}");
        sleep(Duration::from_millis(100)).await;
    }
    client.close();
    owner.stop().await.unwrap();
}
