use axum::{Json, Router, extract::State, response::{Sse, sse::Event as SseEvent}, routing::post};
use futures_util::stream;
use mercury_engine::{CancellationToken, Config, Session, Status};
use serde_json::{Value, json};
use std::{convert::Infallible, sync::{Arc, Mutex}};
use tempfile::tempdir;

type Requests = Arc<Mutex<Vec<Value>>>;

async fn model_fixture() -> (Config, Requests) {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        requests.lock().unwrap().push(body);
        let data = json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]});
        Sse::new(stream::iter([Ok(SseEvent::default().data(data.to_string())), Ok(SseEvent::default().data("[DONE]"))]))
    }
    let requests = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture".into(), api_key: String::new(),
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    (config, requests)
}

#[tokio::test]
async fn a_selected_channel_skill_reaches_the_model_whole_from_every_source() {
    let (config, requests) = model_fixture().await;

    fn delivered(body: &Value) -> String {
        body["messages"].as_array().unwrap().iter().filter_map(|message| message["content"].as_str()).collect::<Vec<_>>().join("\n")
    }
    let sentinel = "FINAL-SENTINEL-DO-NOT-DROP";
    let lines: Vec<_> = (1..=296).map(|line| format!("line {line}")).collect();
    let body = format!("---\nname: demo\ndescription: Fixture\n---\n{}\n{sentinel}\n", lines.join("\n"));
    assert_eq!(body.lines().count(), 301);
    async fn run(session: &mut Session, config: &Config, name: String) {
        let controls = mercury_engine::TurnControls {
            channel_tools: true,
            channel_policy: mercury_engine::ChannelTurnPolicy {
                skills: Some([name.clone()].into()),
                selected_skill: Some(name),
                ..Default::default()
            },
            ..Default::default()
        };
        let (tx, _rx) = async_channel::unbounded();
        session.run_controlled_turn(config.clone(), Default::default(), "read the skill".into(), vec![], tx, CancellationToken::new(), controls).await.unwrap();
    }

    for source in ["workspace", "managed", "catalog"] {
        let profile = tempdir().unwrap();
        let session_dir = tempdir().unwrap();
        let name = match source {
            "workspace" => {
                let dir = session_dir.path().join("workspace/skills/demo");
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("SKILL.md"), &body).unwrap();
                "demo".to_owned()
            }
            "managed" => {
                let store = mercury_engine::managed_skills::Store::new(profile.path());
                let proposal = store.propose(vec![mercury_engine::managed_skills::Operation {
                    name: "demo".into(),
                    action: mercury_engine::managed_skills::SkillAction::Create,
                    expected_revision: None,
                    files: vec![mercury_engine::managed_skills::FileEdit::Put { path: "SKILL.md".into(), content: body.clone() }],
                }]).unwrap();
                store.resolve(&proposal.id, &proposal.revision, true).unwrap();
                "managed:demo".to_owned()
            }
            _ => {
                mercury_engine::skill_catalog::put_documents(profile.path(), "custom/", vec![("custom/demo".into(), body.clone())]).unwrap();
                "catalog:custom/demo".to_owned()
            }
        };
        let mut session = Session::open_channel(session_dir.path(), profile.path()).unwrap();
        run(&mut session, &config, name).await;
        let status = session.history().turns.last().unwrap().status.clone();
        assert!(matches!(status, Status::Complete), "{source}: {status:?}");
        let last = requests.lock().unwrap().last().cloned().unwrap();
        let system = delivered(&last);
        assert_eq!(system.matches(sentinel).count(), 1, "{source}");
        assert!(system.contains("line 296"), "{source}");
    }

    let profile = tempdir().unwrap();
    let session_dir = tempdir().unwrap();
    let id = "NousResearch/hermes-agent/skills/software-development/test-driven-development";
    let name = format!("catalog:{id}");
    let docs: std::collections::BTreeMap<String, String> = serde_json::from_reader(
        flate2::read::GzDecoder::new(&include_bytes!("../assets/catalog/documents.json.gz")[..]),
    ).unwrap();
    let whole = docs[id].trim_end_matches('\n').to_owned();
    assert!(whole.lines().count() > 300, "the bundled document must exceed one old page");
    let last = whole.lines().last().unwrap().to_owned();
    let mut session = Session::open_channel(session_dir.path(), profile.path()).unwrap();
    run(&mut session, &config, name).await;
    let status = session.history().turns.last().unwrap().status.clone();
    assert!(matches!(status, Status::Complete), "bundled: {status:?}");
    let request = requests.lock().unwrap().last().cloned().unwrap();
    let system = delivered(&request);
    assert!(system.contains(&whole), "every bundled line is delivered");
    assert_eq!(system.matches(&last).count(), 1);
}

#[tokio::test]
async fn an_unusable_channel_skill_is_refused_before_inference() {
    let (config, requests) = model_fixture().await;
    let profile = tempdir().unwrap();
    let long = (0..1_100).map(|_| "x".repeat(60)).collect::<Vec<_>>().join("\n");
    mercury_engine::skill_catalog::put_documents(profile.path(), "custom/", vec![
        ("custom/long".into(), long),
        ("custom/off".into(), "---\nname: off\n---\nInstruction\n".into()),
    ]).unwrap();
    mercury_engine::skill_catalog::enable(profile.path(), "custom/off", false).unwrap();
    for (name, expected) in [("catalog:custom/long", "channel turn limit"), ("catalog:custom/off", "disabled or missing")] {
        let session_dir = tempdir().unwrap();
        let mut session = Session::open_channel(session_dir.path(), profile.path()).unwrap();
        let controls = mercury_engine::TurnControls {
            channel_tools: true,
            channel_policy: mercury_engine::ChannelTurnPolicy {
                skills: Some([name.to_owned()].into()),
                selected_skill: Some(name.to_owned()),
                ..Default::default()
            },
            ..Default::default()
        };
        let (tx, _rx) = async_channel::unbounded();
        session.run_controlled_turn(config.clone(), Default::default(), "read".into(), vec![], tx, CancellationToken::new(), controls).await.unwrap();
        let status = session.history().turns.last().unwrap().status.clone();
        let Status::Failed(error) = status else { panic!("{name}: expected a refusal, got {status:?}") };
        assert!(error.contains(expected), "{name}: {error}");
    }
    assert!(requests.lock().unwrap().is_empty(), "a refused skill sends no model request");
}
