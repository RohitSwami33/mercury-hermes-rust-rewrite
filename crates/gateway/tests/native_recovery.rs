//! End-to-end recovery coverage for the native gateway contract.
mod support;

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use mercury_engine::settings::ProfileSettings;
use mercury_gateway::{
    client::{ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};

const PROVIDER_KEY: &str = "synthetic-native-recovery-key";
const KEEP_PROMPT: &str = "Keep this turn: KEEP_SENTINEL.";
const DROP_PROMPT: &str = "Remove this turn: DROP_SENTINEL.";
const NEXT_PROMPT: &str = "Continue after the rewind.";
const TERMINAL_PROMPT: &str = "checkpoint-terminal-fixture";
const IMPORT_PROMPT: &str = "import-terminal-fixture";
const TERMINAL_COMMAND: &str = "printf revised > edit.txt; rm removed.txt";

#[derive(Clone, Default)]
struct ProviderState {
    requests: Arc<Mutex<Vec<Value>>>,
    terminal_calls: Arc<AtomicUsize>,
}

struct Provider {
    origin: String,
    state: ProviderState,
    task: JoinHandle<()>,
}

impl Provider {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = ProviderState::default();
        let app = Router::new()
            .route("/v1/chat/completions", post(complete))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            origin: format!("http://{address}/v1"),
            state,
            task,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.state.requests.lock().unwrap().clone()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn complete(
    State(state): State<ProviderState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    assert_eq!(
        headers
            .get(header::AUTHORIZATION)
            .unwrap()
            .to_str()
            .unwrap(),
        format!("Bearer {PROVIDER_KEY}")
    );
    state.requests.lock().unwrap().push(body.clone());
    let messages = body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let imported = last["content"] == IMPORT_PROMPT;
    let delta = if last["role"] == "user" && (last["content"] == TERMINAL_PROMPT || imported) {
        let arguments = if imported {
            // Imported chats support normal approval, while checkpoint
            // ownership remains restricted to native conversations.
            json!({"command":"printf effect >> edit.txt"})
        } else {
            json!({"command":TERMINAL_COMMAND,"checkpoint_paths":["edit.txt","removed.txt"]})
        };
        let index = state.terminal_calls.fetch_add(1, Ordering::Relaxed);
        json!({"tool_calls":[{"index":0,"id":format!("terminal-{index}"),"type":"function",
            "function":{"name":"terminal","arguments":arguments.to_string()}}]})
    } else if last["role"] == "tool" {
        json!({"content":"Terminal fixture finished."})
    } else {
        json!({"content":"Fixture reply."})
    };
    let finish = if delta.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        ),
    )
}

struct GatewayProcess(Child);

impl GatewayProcess {
    fn start(home: &Path, provider: &Provider) -> Self {
        Self::start_at(
            home,
            provider,
            Path::new(env!("CARGO_BIN_EXE_mercury-gateway")),
        )
    }

    fn start_at(home: &Path, provider: &Provider, binary: &Path) -> Self {
        let child = Command::new(binary)
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(home)
            .env("MERCURY_BASE_URL", &provider.origin)
            .env("MERCURY_MODEL", "native-recovery-fixture")
            .env("MERCURY_API_KEY", PROVIDER_KEY)
            .env_remove("TERMINAL_ENV")
            .env_remove("MERCURY_DASHBOARD_PUBLIC_URL")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for GatewayProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn wait_owner(home: &Path) -> owner::OwnerConnection {
    support::wait_for_owner(home, Duration::from_secs(15)).await
}

async fn connect(home: &Path) -> (owner::OwnerConnection, GatewayClient) {
    let control = wait_owner(home).await;
    let client = GatewayClient::new(ClientOptions::default());
    control.connect(&client).await.unwrap();
    (control, client)
}

async fn next_event(
    receiver: &mut tokio::sync::broadcast::Receiver<ClientMessage>,
    name: &str,
    session_id: &str,
) -> Value {
    timeout(Duration::from_secs(35), async {
        loop {
            if let Ok(ClientMessage::Event(event)) = receiver.recv().await
                && (event["session_id"]
                    .as_str()
                    .is_none_or(|id| id == session_id))
            {
                if event["type"] == name {
                    return event;
                }
                if name == "approval.request" && event["type"] == "message.complete" {
                    panic!(
                        "turn ended before approval with status {}",
                        event["payload"]["status"]
                    );
                }
            }
        }
    })
    .await
    .expect("timed out waiting for native gateway event")
}

async fn submit_complete(
    client: &GatewayClient,
    receiver: &mut tokio::sync::broadcast::Receiver<ClientMessage>,
    session_id: &str,
    submission_id: &str,
    text: &str,
) -> Value {
    let receipt = client
        .request(
            "prompt.submit",
            json!({
                "session_id":session_id,"submission_id":submission_id,"text":text
            }),
        )
        .await
        .unwrap();
    let complete = next_event(receiver, "message.complete", session_id).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    receipt
}

async fn approve_terminal(
    client: &GatewayClient,
    receiver: &mut tokio::sync::broadcast::Receiver<ClientMessage>,
    session_id: &str,
    workspace: &Path,
) {
    let request = next_event(receiver, "approval.request", session_id).await;
    assert_eq!(request["payload"]["tool_name"], "terminal", "{request}");
    assert_checkpoint_approval(&request, workspace);
    approve_once(client, receiver, session_id, request).await;
}

async fn approve_once(
    client: &GatewayClient,
    receiver: &mut tokio::sync::broadcast::Receiver<ClientMessage>,
    session_id: &str,
    request: Value,
) {
    client
        .request(
            "approval.respond",
            json!({
                "session_id":session_id,
                "prompt_id":request["payload"]["prompt_id"],
                "execution_generation":request["execution_generation"],
                "choice":"once"
            }),
        )
        .await
        .unwrap();
    let complete = next_event(receiver, "message.complete", session_id).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
}

fn assert_checkpoint_approval(event: &Value, workspace: &Path) {
    let call = event["payload"]["command"]
        .as_str()
        .expect("approval includes the terminal call");
    let arguments = call
        .strip_prefix("terminal(")
        .and_then(|call| call.strip_suffix(')'))
        .expect("terminal approval command uses the native tool call form");
    let arguments: Value =
        serde_json::from_str(arguments).expect("terminal approval arguments are JSON");
    assert_eq!(
        arguments["checkpoint_paths"],
        json!(["edit.txt", "removed.txt"])
    );

    let cwd = arguments["workdir"]
        .as_str()
        .expect("checkpoint approval freezes the working directory");
    assert_eq!(Path::new(cwd), workspace.canonicalize().unwrap());
}

async fn deny_terminal(
    client: &GatewayClient,
    receiver: &mut tokio::sync::broadcast::Receiver<ClientMessage>,
    session_id: &str,
    workspace: &Path,
) {
    let request = next_event(receiver, "approval.request", session_id).await;
    assert_eq!(request["payload"]["tool_name"], "terminal", "{request}");
    assert_checkpoint_approval(&request, workspace);
    client
        .request(
            "approval.respond",
            json!({
                "session_id":session_id,
                "prompt_id":request["payload"]["prompt_id"],
                "execution_generation":request["execution_generation"],
                "choice":"deny"
            }),
        )
        .await
        .unwrap();
    let complete = next_event(receiver, "message.complete", session_id).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
}

fn update_settings(home: &Path, changes: Value) {
    ProfileSettings::update(home, changes.as_object().unwrap()).unwrap();
}

fn import_for_restart(source: &Path, home: &Path, workspace: &Path) -> (String, String) {
    use base64::Engine as _;
    use mercury_library::{Library, preview_upstream_profile};
    use std::fs;

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jX6kAAAAASUVORK5CYII=";
    fs::create_dir_all(source.join("attachments")).unwrap();
    fs::write(
        source.join("attachments/pixel.png"),
        base64::engine::general_purpose::STANDARD
            .decode(png)
            .unwrap(),
    )
    .unwrap();
    let original = source.join("missing-project");
    let db = rusqlite::Connection::open(source.join("state.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL, cwd TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL);
         INSERT INTO messages VALUES (1,'reviewed','user','Read @file:attachments/pixel.png',2),
             (2,'reviewed','assistant','Original reply',3);",
    ).unwrap();
    db.execute(
        "INSERT INTO sessions VALUES ('reviewed','cli',1,?1)",
        [original.to_str().unwrap()],
    )
    .unwrap();
    drop(db);
    let library = Library::open(home).unwrap();
    let preview = preview_upstream_profile(source).unwrap();
    let remaps = std::collections::BTreeMap::from([(original, workspace.to_owned())]);
    let report = library
        .import_upstream_profile_with_workspaces(source, &preview, &remaps)
        .unwrap();
    assert_eq!(report.conversations.len(), 1);
    (report.conversations[0].session.id.clone(), png.into())
}

#[tokio::test]
async fn imported_chat_keeps_one_approved_effect_and_receipt_across_owner_restart() {
    check_import_restart(Path::new(env!("CARGO_BIN_EXE_mercury-gateway"))).await;
}

#[tokio::test]
#[ignore = "requires an explicitly selected release candidate"]
async fn packaged_gateway_resumes_an_imported_chat() {
    let candidate = std::path::PathBuf::from(
        std::env::var_os("MERCURY_TEST_GATEWAY_CANDIDATE")
            .expect("select a staged gateway executable"),
    );
    assert!(candidate.is_absolute() && candidate.is_file());
    check_import_restart(&candidate).await;
}

fn candidate_digest(binary: &Path) -> String {
    use std::io::Read;
    let mut file = std::fs::File::open(binary).unwrap();
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut chunk = [0; 64 * 1024];
    loop {
        let count = file.read(&mut chunk).unwrap();
        if count == 0 {
            break;
        }
        hash.update(&chunk[..count]);
    }
    hash.finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn check_import_restart(binary: &Path) {
    use std::fs;

    let digest = candidate_digest(binary);

    let root = TempDir::new().unwrap();
    let source = root.path().join("source");
    let home = root.path().join("native");
    let workspace = root.path().join("replacement");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("edit.txt"), "").unwrap();
    let (id, png) = import_for_restart(&source, &home, &workspace);
    let original = fs::read(source.join("state.db")).unwrap();
    update_settings(
        &home,
        json!({"checkpoints_enabled":true,"approval_mode":"manual"}),
    );

    let provider = Provider::start().await;
    let mut process = GatewayProcess::start_at(&home, &provider, binary);
    let (owner, sender) = connect(&home).await;
    let (other, approver) = connect(&home).await;
    assert_eq!(owner.instance_id(), other.instance_id());
    let session = json!({"session_id":id});
    for client in [&sender, &approver] {
        let before = client
            .request("session.resume", session.clone())
            .await
            .unwrap();
        assert!(before["messages"].to_string().contains("Original reply"));
    }
    let mut events = approver.subscribe();
    let prompt = json!({"session_id":id,"submission_id":"import-once","text":IMPORT_PROMPT});
    let admitted = sender
        .request("prompt.submit", prompt.clone())
        .await
        .unwrap();
    let request = next_event(&mut events, "approval.request", &id).await;
    assert_eq!(request["payload"]["tool_name"], "terminal");
    assert!(
        request["payload"]["command"]
            .as_str()
            .unwrap()
            .contains("printf effect >> edit.txt")
    );
    approve_once(&approver, &mut events, &id, request).await;
    let query =
        json!({"session_id":id,"admission_id":admitted["admission_id"],"include_result":true});
    let receipt = sender
        .request("prompt.receipt", query.clone())
        .await
        .unwrap();
    assert_eq!(receipt["status"], "terminal");
    assert_eq!(receipt["outcome"], "complete");
    assert!(
        provider.requests()[0]["messages"]
            .to_string()
            .contains(&format!("data:image/png;base64,{png}"))
    );
    assert_eq!(
        fs::read_to_string(workspace.join("edit.txt")).unwrap(),
        "effect"
    );
    let requests = provider.requests().len();

    sender.close();
    approver.close();
    owner.stop().await.unwrap();
    assert!(process.0.wait().unwrap().success());
    process = GatewayProcess::start_at(&home, &provider, binary);
    let (next, client) = connect(&home).await;
    assert_ne!(owner.instance_id(), next.instance_id());
    let reopened = client.request("session.resume", session).await.unwrap();
    assert!(
        reopened["messages"]
            .to_string()
            .contains("Terminal fixture finished.")
    );
    let replay = client.request("prompt.submit", prompt).await.unwrap();
    assert_eq!(replay["admission_id"], admitted["admission_id"]);
    let after = client.request("prompt.receipt", query).await.unwrap();
    assert_eq!(after["admission_id"], receipt["admission_id"]);
    assert_eq!(after["outcome"], receipt["outcome"]);
    assert!(receipt["result"].is_object());
    assert_eq!(after["result"], receipt["result"]);
    client.close();
    next.stop().await.unwrap();
    assert!(process.0.wait().unwrap().success());
    assert_eq!(provider.requests().len(), requests);
    assert_eq!(
        fs::read_to_string(workspace.join("edit.txt")).unwrap(),
        "effect"
    );
    assert_eq!(fs::read(source.join("state.db")).unwrap(), original);
    assert!(mercury_library::preview_upstream_profile(&source).is_ok());
    assert_eq!(candidate_digest(binary), digest);
    eprintln!(
        "{} {} sha256={digest} imported chat, attachment, second-client approval, restart, one effect passed",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
}

#[tokio::test]
async fn native_rewind_preview_fences_reconnects_and_replays_after_restart() {
    let provider = Provider::start().await;
    let home = TempDir::new().unwrap();
    let mut process = GatewayProcess::start(home.path(), &provider);
    let (control, client) = connect(home.path()).await;
    let mut events = client.subscribe();
    let session = client
        .request(
            "session.create",
            json!({"source":"gui","title":"Rewind fixture"}),
        )
        .await
        .unwrap();
    let session_id = session["session_id"].as_str().unwrap();

    submit_complete(&client, &mut events, session_id, "rewind-keep", KEEP_PROMPT).await;
    let second =
        submit_complete(&client, &mut events, session_id, "rewind-drop", DROP_PROMPT).await;
    let before = client
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap();
    let target = before["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["text"] == KEEP_PROMPT)
        .and_then(|message| message["turn_id"].as_str())
        .expect("canonical history exposes the selected turn id");
    let old_head = before["last_sequence"].as_u64().unwrap();
    let epoch = client.request("runtime.describe", json!({})).await.unwrap()["authority_epoch"]
        .as_u64()
        .unwrap();
    let preview = client
        .request(
            "session.rewind.preview",
            json!({
                "session_id":session_id,"through_turn_id":target
            }),
        )
        .await
        .unwrap();
    assert_eq!(preview["kept_turns"], 1);
    assert_eq!(preview["removed_turns"], 1);
    assert_eq!(preview["authority_epoch"], epoch);
    assert_eq!(preview["revision"], before["revision"]);
    assert_eq!(
        preview["execution_generation"],
        before["execution_generation"]
    );

    let mutation = json!({
        "session_id":session_id,"operation":"rewind","request_id":"native-recovery-rewind-once",
        "expected_revision":preview["revision"],
        "expected_generation":preview["execution_generation"],
        "expected_authority_epoch":preview["authority_epoch"],
        "payload":{"through_turn_id":target}
    });
    let changed = client
        .request("session.mutate", mutation.clone())
        .await
        .unwrap();
    assert_eq!(changed["kept_turns"], 1);
    assert_eq!(changed["removed_turns"], 1);
    assert_eq!(
        changed["revision"].as_u64(),
        preview["revision"].as_u64().map(|n| n + 1)
    );
    assert_eq!(
        changed["execution_generation"].as_u64(),
        preview["execution_generation"].as_u64().map(|n| n + 1)
    );
    let gap = client.request("session.events.since", json!({
        "session_id":session_id,"last_sequence":old_head,"replay_epoch":before["replay_epoch"]
    })).await.unwrap();
    assert_eq!(gap["snapshot_required"], true);

    let receipt = client
        .request(
            "prompt.receipt",
            json!({
                "session_id":session_id,"admission_id":second["admission_id"],"include_result":true
            }),
        )
        .await
        .unwrap();
    assert_eq!(receipt["status"], "terminal");
    assert_eq!(receipt["outcome"], "rewound");
    let current = client
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(current["message_count"], 2);
    assert!(
        current["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["text"] != DROP_PROMPT)
    );

    client.close();
    control.stop().await.unwrap();
    process.0.wait().unwrap();
    process = GatewayProcess::start(home.path(), &provider);
    let (restarted_control, restarted) = connect(home.path()).await;
    let reopened = restarted
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(reopened["message_count"], 2);
    assert!(
        reopened["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["text"] != DROP_PROMPT)
    );
    let replayed = restarted
        .request("session.mutate", mutation.clone())
        .await
        .unwrap();
    assert_eq!(
        replayed, changed,
        "same rewind identity returns its durable receipt after owner restart"
    );
    let conflicting = restarted.request("session.mutate", json!({
        "session_id":session_id,"operation":"rewind","request_id":"native-recovery-rewind-once",
        "expected_revision":preview["revision"],"expected_generation":preview["execution_generation"],
        "expected_authority_epoch":preview["authority_epoch"],"payload":{"through_turn_id":"different-turn"}
    })).await.unwrap_err();
    assert!(
        conflicting.reason().is_some(),
        "conflicting rewind key must fail: {conflicting}"
    );
    let stale = restarted.request("session.mutate", json!({
        "session_id":session_id,"operation":"rewind","request_id":"native-recovery-stale-preview",
        "expected_revision":preview["revision"],"expected_generation":preview["execution_generation"],
        "expected_authority_epoch":preview["authority_epoch"],"payload":{"through_turn_id":target}
    })).await.unwrap_err();
    assert!(
        stale.reason().is_some(),
        "old preview fence must fail: {stale}"
    );

    let calls_before_retry = provider.requests().len();
    let repeated = restarted
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"rewind-drop","text":DROP_PROMPT}),
        )
        .await
        .unwrap();
    assert_eq!(repeated["admission_id"], second["admission_id"]);
    assert_eq!(
        restarted
            .request(
                "prompt.submit",
                json!({
                    "session_id":session_id,"submission_id":"rewind-drop","text":"Different input"
                })
            )
            .await
            .unwrap_err()
            .reason(),
        Some("admission_conflict")
    );
    assert_eq!(
        provider.requests().len(),
        calls_before_retry,
        "rewound submission retry does not execute again"
    );

    let mut after_events = restarted.subscribe();
    let next = submit_complete(
        &restarted,
        &mut after_events,
        session_id,
        "rewind-next-turn",
        NEXT_PROMPT,
    )
    .await;
    assert_eq!(next["status"], "started");
    let request = provider.requests().last().cloned().unwrap();
    assert!(
        !request.to_string().contains(DROP_PROMPT),
        "next model call must omit the removed user turn"
    );
    assert!(request.to_string().contains(KEEP_PROMPT));

    restarted.close();
    restarted_control.stop().await.unwrap();
    process.0.wait().unwrap();
}

#[tokio::test]
async fn terminal_checkpoints_survive_reopen_and_restore_only_reviewed_workspace_state() {
    let provider = Provider::start().await;
    let home = TempDir::new().unwrap();
    let workspace = home.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("edit.txt"), "original\n").unwrap();
    std::fs::write(workspace.join("removed.txt"), "restore me\n").unwrap();
    update_settings(
        home.path(),
        json!({"checkpoints_enabled":true,"approval_mode":"manual"}),
    );

    let mut process = GatewayProcess::start(home.path(), &provider);
    let (control, client) = connect(home.path()).await;
    let mut events = client.subscribe();
    let session = client
        .request(
            "session.create",
            json!({
                "source":"gui","title":"Checkpoint owner","cwd":workspace.to_string_lossy()
            }),
        )
        .await
        .unwrap();
    let session_id = session["session_id"].as_str().unwrap();
    let before_denial = client
        .request("rollback.list", json!({"session_id":session_id}))
        .await
        .unwrap();
    let before_denial_count = before_denial["checkpoints"].as_array().unwrap().len();
    client
        .request(
            "prompt.submit",
            json!({
                "session_id":session_id,"submission_id":"terminal-write-denied","text":TERMINAL_PROMPT
            }),
        )
        .await
        .unwrap();
    deny_terminal(&client, &mut events, session_id, &workspace).await;
    assert_eq!(
        std::fs::read_to_string(workspace.join("edit.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("removed.txt")).unwrap(),
        "restore me\n"
    );
    let after_denial = client
        .request("rollback.list", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(
        after_denial["checkpoints"].as_array().unwrap().len(),
        before_denial_count,
        "a denied terminal request leaves checkpoint inventory unchanged"
    );

    client
        .request(
            "prompt.submit",
            json!({
                "session_id":session_id,"submission_id":"terminal-write-one","text":TERMINAL_PROMPT
            }),
        )
        .await
        .unwrap();
    approve_terminal(&client, &mut events, session_id, &workspace).await;
    assert_eq!(
        std::fs::read_to_string(workspace.join("edit.txt")).unwrap(),
        "revised"
    );
    assert!(!workspace.join("removed.txt").exists());

    client.close();
    control.stop().await.unwrap();
    process.0.wait().unwrap();
    process = GatewayProcess::start(home.path(), &provider);
    let (reopened_control, reopened) = connect(home.path()).await;
    reopened
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap();
    let list = reopened
        .request("rollback.list", json!({"session_id":session_id}))
        .await
        .unwrap();
    let checkpoints = list["checkpoints"].as_array().expect("checkpoint list");
    let checkpoint = checkpoints
        .iter()
        .find(|checkpoint| {
            checkpoint["hash"]
                .as_str()
                .is_some_and(|hash| hash.starts_with("terminal-"))
                && checkpoint["paths"].as_array().is_some_and(|paths| {
                    paths.contains(&json!("edit.txt")) && paths.contains(&json!("removed.txt"))
                })
        })
        .expect("one terminal checkpoint covers both selected files");
    assert_eq!(checkpoint["state"], "ready");
    let hash = checkpoint["hash"].as_str().unwrap().to_owned();

    let sibling = reopened
        .request(
            "session.create",
            json!({
                "source":"gui","title":"Sibling workspace session","cwd":workspace.to_string_lossy()
            }),
        )
        .await
        .unwrap();
    reopened
        .request(
            "session.resume",
            json!({"session_id":sibling["session_id"]}),
        )
        .await
        .unwrap();
    assert!(
        reopened
            .request(
                "rollback.diff",
                json!({"session_id":sibling["session_id"],"hash":hash})
            )
            .await
            .is_err(),
        "another session sharing the same cwd cannot use this checkpoint"
    );

    let review = reopened
        .request(
            "rollback.diff",
            json!({"session_id":session_id,"hash":hash}),
        )
        .await
        .unwrap();
    assert!(review["diff"].as_str().is_some());
    let confirmation = review["confirmation"]
        .as_str()
        .expect("review returns a confirmation value");
    assert!(
        reopened
            .request(
                "rollback.restore",
                json!({
                    "session_id":session_id,"hash":hash,"confirmation":confirmation
                })
            )
            .await
            .is_err(),
        "reviewing a checkpoint does not confirm a restore"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("edit.txt")).unwrap(),
        "revised"
    );
    assert!(!workspace.join("removed.txt").exists());
    let restored = reopened
        .request(
            "rollback.restore",
            json!({
                "session_id":session_id,"hash":hash,"confirmation":confirmation,"confirm":true
            }),
        )
        .await
        .unwrap();
    assert_eq!(restored["success"], true);
    assert_eq!(restored["restored_files"].as_array().unwrap().len(), 2);
    assert_eq!(
        std::fs::read_to_string(workspace.join("edit.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("removed.txt")).unwrap(),
        "restore me\n"
    );

    // Generate another checkpoint, then change a selected file after review.
    let mut events = reopened.subscribe();
    reopened
        .request(
            "prompt.submit",
            json!({
                "session_id":session_id,"submission_id":"terminal-write-two","text":TERMINAL_PROMPT
            }),
        )
        .await
        .unwrap();
    approve_terminal(&reopened, &mut events, session_id, &workspace).await;
    let refreshed = reopened
        .request("rollback.list", json!({"session_id":session_id}))
        .await
        .unwrap();
    let latest = refreshed["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|checkpoint| {
            checkpoint["hash"]
                .as_str()
                .is_some_and(|candidate| candidate != hash && candidate.starts_with("terminal-"))
        })
        .expect("second terminal checkpoint");
    let latest_hash = latest["hash"].as_str().unwrap().to_owned();
    let second_review = reopened
        .request(
            "rollback.diff",
            json!({"session_id":session_id,"hash":latest_hash}),
        )
        .await
        .unwrap();
    let second_confirmation = second_review["confirmation"].as_str().unwrap();
    std::fs::write(workspace.join("edit.txt"), "external edit\n").unwrap();
    assert!(reopened.request("rollback.restore", json!({
        "session_id":session_id,"hash":latest_hash,"confirmation":second_confirmation,"confirm":true
    })).await.is_err(), "restore refuses to overwrite a post-review external edit");
    assert_eq!(
        std::fs::read_to_string(workspace.join("edit.txt")).unwrap(),
        "external edit\n"
    );

    reopened.close();
    reopened_control.stop().await.unwrap();
    process.0.wait().unwrap();
}
