//! Private consolidation against a loopback provider and a native owner.
mod support;

use axum::{Json, Router, body::Body, http::header, response::IntoResponse, routing::post};
use mercury_engine::managed_skills::{
    FileEdit, Operation, ProposalOrigin, ProposalSource, SkillAction, Store,
};
use mercury_gateway::client::{ClientOptions, GatewayClient};
use serde_json::{Value, json};
use std::{
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;

const COMBINED: &str = "---\nname: umbrella\ndescription: Example\n---\nCombined procedure";

struct Gateway(std::process::Child);
impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn consolidation_is_reviewed_and_replayable() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path());
    for name in ["umbrella", "member", "protected", "unrelated", "bad-draft"] {
        let document = format!("---\nname: {name}\ndescription: Example\n---\nOriginal {name}");
        let review = store
            .propose_from(
                vec![Operation {
                    name: name.into(),
                    action: SkillAction::Create,
                    expected_revision: None,
                    files: vec![FileEdit::Put {
                        path: "SKILL.md".into(),
                        content: document,
                    }],
                }],
                ProposalSource {
                    origin: ProposalOrigin::AgentAuthored,
                    session_id: None,
                },
            )
            .unwrap();
        store.resolve(&review.id, &review.revision, true).unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(move |Json(request): Json<Value>| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(request["messages"].as_array().unwrap().len(), 2);
                assert!(request["tools"].is_null() || request["tools"].as_array().is_some_and(Vec::is_empty));
                let input: Value = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
                assert_eq!(input["target"], "umbrella");
                let answer = match input["candidates"][1]["name"].as_str().unwrap() {
                    "unrelated" => json!({"operations":[]}).to_string(),
                    "bad-draft" => "invalid proposal".into(),
                    "member" => json!({"operations":[{"name":"umbrella","action":"edit","files":[{"action":"put","path":"SKILL.md","content":COMBINED}]},{"name":"member","action":"archive"}]}).to_string(),
                    name => panic!("unexpected candidate {name}"),
                };
                let event = json!({"choices":[{"index":0,"delta":{"content":answer},"finish_reason":"stop"}]});
                ([(header::CONTENT_TYPE, "text/event-stream")], Body::from(format!("data: {event}\n\ndata: [DONE]\n\n"))).into_response()
            }
        }))).await.unwrap();
    });
    let mut gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(home.path())
            .env("MERCURY_BASE_URL", url)
            .env("MERCURY_MODEL", "consolidation-fixture")
            .env("MERCURY_API_KEY", "")
            .env("MERCURY_MCP_URL", "")
            .env_remove("MERCURY_PROVIDER_KIND")
            .env_remove("MERCURY_CLIPROXYAPI_SETTINGS")
            .env_remove("APPIMAGE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(30)).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
        .request(
            "skill.curator.configure",
            json!({
                "policy":{"idle_seconds":1,"interval_seconds":1,"stale_days":14,"archive_days":30}
            }),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = client
                .request("skill.curator.status", json!({}))
                .await
                .unwrap();
            if status["last_run_ms"].is_number() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("the deterministic curator should complete a pass");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    client
        .request(
            "skill.protect",
            json!({"name":"protected","expected_revision":1,"protected":true}),
        )
        .await
        .unwrap();
    assert!(
        client
            .request(
                "skill.curator.consolidate",
                json!({"target":"umbrella","members":["protected"]})
            )
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let no_change = client
        .request(
            "skill.curator.consolidate",
            json!({
                "target":"umbrella","members":["unrelated"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(no_change["status"], "no_change");
    let malformed = client
        .request(
            "skill.curator.consolidate",
            json!({
                "target":"umbrella","members":["bad-draft"]
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(malformed.reason(), Some("invalid_skill_draft"));
    assert!(store.reviews().unwrap().is_empty());
    let request =
        json!({"target":"umbrella","members":["member"],"request_id":"fixture-consolidation"});
    let pending = client
        .request("skill.curator.consolidate", request.clone())
        .await
        .unwrap();
    assert_eq!(pending["status"], "pending", "{pending}");
    let review = &pending["review"];
    let detail = client
        .request("skill.review.get", json!({"proposal_id":review["id"]}))
        .await
        .unwrap();
    assert!(detail["changes"].to_string().contains("Combined procedure"));
    assert_eq!(
        client
            .request("skill.curator.consolidate", request)
            .await
            .unwrap()["review"],
        *review
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        store
            .read("umbrella", None, false)
            .unwrap()
            .content
            .contains("Original umbrella")
    );
    assert!(
        store
            .read("member", None, false)
            .unwrap()
            .content
            .contains("Original member")
    );
    let approved = client
        .request(
            "skill.review.approve",
            json!({"proposal_id":review["id"],"expected_revision":review["revision"]}),
        )
        .await
        .unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(
        store.read("umbrella", None, false).unwrap().content,
        COMBINED
    );
    assert!(store.read("member", None, false).is_err());
    let archived = store.read("member", None, true).unwrap();
    assert!(archived.content.contains("Original member"));
    client
        .request(
            "skill.curator.restore",
            json!({"name":"member","expected_revision":archived.skill.revision}),
        )
        .await
        .unwrap();
    assert!(
        store
            .read("member", None, false)
            .unwrap()
            .content
            .contains("Original member")
    );
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args([
            "gateway",
            "skills",
            "curator",
            "consolidate",
            "umbrella",
            "member",
            "--data-dir",
        ])
        .arg(home.path())
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cli["status"], "pending", "{cli}");
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    client.close();
    owner.stop().await.unwrap();
    gateway.0.wait().unwrap();
    provider.abort();
}
