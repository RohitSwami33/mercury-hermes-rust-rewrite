//! Headless native managed-skill lifecycle fixtures.
//!
//! The model provider is deliberately a loopback SSE server.  It asks for the
//! native `skill_manage` tool, then asks for ordinary `skills_list` and
//! `skill_view` reads.  Review mutations use the private owner connection; the
//! ordinary native ticket must not be able to forward them.

use axum::{
    Json, Router,
    body::Body,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use mercury_engine::{
    Config,
    managed_skills::{FileEdit, Operation, SkillAction, Store},
    settings::ProfileSettings,
};
use mercury_gateway::{
    client::{ClientError, ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    task::JoinHandle,
    time::timeout,
};

const FIXTURE_TOKEN: &str = "managed-skills-fixture-token-local-only";

struct Client {
    client: GatewayClient,
    events: tokio::sync::broadcast::Receiver<ClientMessage>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.client.close();
    }
}

impl Client {
    async fn native(gateway: &ProcessGateway) -> Self {
        let client = GatewayClient::new(ClientOptions::default());
        let events = client.subscribe();
        client
            .connect_native(&gateway.http_url(), FIXTURE_TOKEN)
            .await
            .unwrap();
        let mut this = Self { client, events };
        let ready = this.event("gateway.ready").await;
        assert_eq!(ready["payload"]["session_authority"], true);
        this
    }

    async fn ok(&self, method: &str, params: Value) -> Value {
        self.client
            .request(method, params)
            .await
            .unwrap_or_else(|error| panic!("{method}: {error:?}"))
    }

    async fn event(&mut self, name: &str) -> Value {
        timeout(Duration::from_secs(30), async {
            loop {
                if let ClientMessage::Event(event) = self.events.recv().await.unwrap()
                    && event["type"] == name
                {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("gateway did not send {name}"))
    }
}

struct ProcessGateway {
    process: Child,
    endpoint: Value,
    home: std::path::PathBuf,
}

impl ProcessGateway {
    async fn start(home: &Path, provider: &SkillProvider) -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
            .args(["gateway", "run", "--port", "0", "--data-dir"])
            .arg(home)
            .env("MERCURY_BASE_URL", &provider.config().base_url)
            .env("MERCURY_MODEL", &provider.config().model)
            .env("MERCURY_API_KEY", &provider.config().api_key)
            .env("MERCURY_GATEWAY_SERVER_TOKEN", FIXTURE_TOKEN)
            .env_remove("APPIMAGE")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut stdout = BufReader::new(process.stdout.take().unwrap());
        timeout(Duration::from_secs(30), stdout.read_line(&mut line))
            .await
            .expect("gateway did not publish its listener")
            .unwrap();
        Self {
            process,
            endpoint: serde_json::from_str(&line).unwrap(),
            home: home.to_owned(),
        }
    }

    fn http_url(&self) -> String {
        self.endpoint["http_url"].as_str().unwrap().to_owned()
    }

    async fn shutdown(mut self) {
        owner::discover(&self.home)
            .await
            .unwrap()
            .unwrap()
            .stop()
            .await
            .unwrap();
        let exit = timeout(Duration::from_secs(30), self.process.wait())
            .await
            .expect("gateway did not exit")
            .unwrap();
        assert!(exit.success());
    }
}

#[derive(Default)]
struct ProbeState {
    list_results: Vec<Value>,
    view_results: Vec<Value>,
    advertised_manage: bool,
}

struct SkillProvider {
    address: SocketAddr,
    state: Arc<Mutex<ProbeState>>,
    task: JoinHandle<()>,
}

impl Drop for SkillProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SkillProvider {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(ProbeState::default()));
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/v1/chat/completions",
                    post(move |Json(request): Json<Value>| {
                        respond(request, Arc::clone(&task_state))
                    }),
                ),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            state,
            task,
        }
    }

    fn config(&self) -> Config {
        Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: format!("http://{}/v1", self.address),
            model: "managed-skills-fixture".into(),
            api_key: String::new(),
        }
    }

    fn clear_reads(&self) {
        let mut state = self.state.lock().unwrap();
        state.list_results.clear();
        state.view_results.clear();
    }
}

const SKILL: &str = "---\nname: aurora\ndescription: A bounded Aurora review procedure.\n---\n# Aurora\n\nUse the Aurora checklist.\n";
const UPDATED_SKILL: &str = "---\nname: aurora\ndescription: A bounded Aurora review procedure.\n---\n# Aurora\n\nUse the updated Aurora checklist.\n";
const GUIDE: &str = "The Aurora support guide.\n";

fn sse(delta: Value, finish: &str) -> Response {
    let event = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from(format!("data: {event}\n\ndata: [DONE]\n\n")),
    )
        .into_response()
}

fn tool(id: &str, name: &str, args: Value) -> Value {
    json!({"index":0,"id":id,"function":{"name":name,"arguments":args.to_string()}})
}

async fn respond(request: Value, state: Arc<Mutex<ProbeState>>) -> Response {
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let user = last["content"].as_str().unwrap_or_default();
    let has_tool = |name: &str| {
        request["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|spec| spec["function"]["name"] == name))
    };

    if last["role"] == "user" && user.contains("stage create") {
        assert!(
            has_tool("skill_manage"),
            "attended native turn did not advertise skill_manage"
        );
        state.lock().unwrap().advertised_manage = true;
        return sse(
            json!({"tool_calls":[tool("skill-create", "skill_manage", json!({
                "action":"propose", "operations":[{"name":"aurora","action":"create","files":[
                    {"action":"put","path":"SKILL.md","content":SKILL},
                    {"action":"put","path":"references/guide.txt","content":GUIDE},
                ]}],
            }))]}),
            "tool_calls",
        );
    }
    if last["role"] == "user" && user.contains("stage edit") {
        assert!(
            has_tool("skill_manage"),
            "edit turn did not advertise skill_manage"
        );
        return sse(
            json!({"tool_calls":[tool("skill-edit", "skill_manage", json!({
                "action":"propose", "operations":[{"name":"aurora","action":"edit","expected_revision":1,"files":[
                    {"action":"put","path":"SKILL.md","content":UPDATED_SKILL},
                ]}],
            }))]}),
            "tool_calls",
        );
    }
    if last["role"] == "user" && user.contains("discover managed skill") {
        assert!(has_tool("skills_list"));
        return sse(
            json!({"tool_calls":[tool("skill-list", "skills_list", json!({}))]}),
            "tool_calls",
        );
    }
    if last["tool_call_id"] == "skill-create" || last["tool_call_id"] == "skill-edit" {
        return sse(
            json!({"content":"The managed-skill review is staged."}),
            "stop",
        );
    }
    if last["tool_call_id"] == "skill-list" {
        let listing: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        state.lock().unwrap().list_results.push(listing.clone());
        if listing.to_string().contains("managed:aurora") {
            assert!(has_tool("skill_view"));
            return sse(
                json!({"tool_calls":[tool("skill-main", "skill_view", json!({"name":"managed:aurora"}))]}),
                "tool_calls",
            );
        }
        return sse(
            json!({"content":"No approved managed skill is visible."}),
            "stop",
        );
    }
    if last["tool_call_id"] == "skill-main" {
        let view: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert!(
            view.to_string().contains("Aurora"),
            "approved SKILL.md was not readable: {view}"
        );
        state.lock().unwrap().view_results.push(view);
        return sse(
            json!({"tool_calls":[tool("skill-support", "skill_view", json!({
                "name":"managed:aurora", "file_path":"references/guide.txt"
            }))]}),
            "tool_calls",
        );
    }
    if last["tool_call_id"] == "skill-support" {
        let view: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert!(
            view.to_string().contains(GUIDE.trim()),
            "support file was not readable: {view}"
        );
        state.lock().unwrap().view_results.push(view);
        return sse(
            json!({"content":"Managed skill discovery complete."}),
            "stop",
        );
    }
    sse(json!({"content":"Fixture complete."}), "stop")
}

async fn start_gateway(home: &Path, provider: &SkillProvider) -> ProcessGateway {
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("manual"));
    changes.insert("skill_tools".into(), json!(true));
    ProfileSettings::update(home, &changes).unwrap();
    ProcessGateway::start(home, provider).await
}

async fn private_request(home: &Path, method: &str, params: Value) -> anyhow::Result<Value> {
    let control = owner::discover(home).await?.expect("owner control socket");
    let client = GatewayClient::new(ClientOptions::default());
    control.connect(&client).await?;
    let result = client.request(method, params).await;
    client.close();
    Ok(result?)
}

async fn approve_tool(client: &mut Client, session_id: &str, name: &str) {
    let request = client.event("approval.request").await;
    assert_eq!(request["payload"]["tool_name"], name);
    client
        .ok(
            "approval.respond",
            json!({
                "session_id":session_id,
                "prompt_id":request["payload"]["prompt_id"],
                "execution_generation":request["execution_generation"],
                "choice":"once",
            }),
        )
        .await;
}

async fn run_turn(
    client: &mut Client,
    session_id: &str,
    submission_id: &str,
    text: &str,
    tools: &[&str],
) {
    client
        .ok(
            "prompt.submit",
            json!({
                "session_id":session_id, "submission_id":submission_id, "text":text,
            }),
        )
        .await;
    for name in tools {
        approve_tool(client, session_id, name).await;
    }
    let complete = client.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
}

#[tokio::test]
async fn managed_skill_review_is_private_exact_and_persistent() {
    let provider = SkillProvider::start().await;
    let home = TempDir::new().unwrap();
    let gateway = start_gateway(home.path(), &provider).await;
    let mut public = Client::native(&gateway).await;
    let session = public
        .ok("session.create", json!({"title":"Managed skill fixture"}))
        .await;
    let sid = session["session_id"].as_str().unwrap().to_owned();

    // A canonical public/native ticket is still not the private owner grant.
    let forwarded = public
        .client
        .request("skill.review.list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(forwarded.reason(), Some("permission_denied"));

    run_turn(
        &mut public,
        &sid,
        "managed-create",
        "stage create",
        &["skill_manage"],
    )
    .await;
    assert!(provider.state.lock().unwrap().advertised_manage);

    // A staged proposal never enters ordinary discovery, even before the
    // private operator settles its review.
    let mut next = Client::native(&gateway).await;
    let next_session = next
        .ok("session.create", json!({"title":"Before approval"}))
        .await;
    let next_sid = next_session["session_id"].as_str().unwrap().to_owned();
    run_turn(
        &mut next,
        &next_sid,
        "hidden-before-approval",
        "discover managed skill",
        &["skills_list"],
    )
    .await;
    assert!(
        provider
            .state
            .lock()
            .unwrap()
            .list_results
            .iter()
            .any(|row| !row.to_string().contains("managed:aurora"))
    );

    let reviews = private_request(home.path(), "skill.review.list", json!({}))
        .await
        .unwrap();
    let review = reviews["reviews"]
        .as_array()
        .unwrap()
        .first()
        .unwrap()
        .clone();
    let proposal_id = review["id"].as_str().unwrap().to_owned();
    let review_revision = review["revision"].clone();
    let detail = private_request(
        home.path(),
        "skill.review.get",
        json!({"proposal_id":proposal_id}),
    )
    .await
    .unwrap();
    assert_eq!(detail["id"], proposal_id);
    assert!(
        detail["changes"]
            .to_string()
            .contains("references/guide.txt")
    );
    assert!(detail["changes"].to_string().contains("Aurora"));
    let approved = private_request(
        home.path(),
        "skill.review.approve",
        json!({
            "proposal_id":proposal_id, "expected_revision":review_revision,
        }),
    )
    .await
    .unwrap();
    assert_eq!(approved["id"], proposal_id);
    assert_eq!(approved["status"], "approved");
    let graph = private_request(home.path(), "skill.learning.graph", json!({"name":"aurora"}))
        .await.unwrap();
    let skill = &graph["skills"][0];
    assert_eq!(skill["origin"], "agent_authored");
    assert_eq!(skill["revisions"][0]["session_id"], sid);
    assert_eq!(skill["revisions"][0]["review_id"], proposal_id);
    drop((public, next));
    gateway.shutdown().await;

    // Reopen the same profile and use a fresh session: approved main and
    // supporting files are now visible through the ordinary tools.
    provider.clear_reads();
    let gateway = start_gateway(home.path(), &provider).await;
    let mut reopened = Client::native(&gateway).await;
    let fresh = reopened
        .ok("session.create", json!({"title":"After restart"}))
        .await;
    let fresh_sid = fresh["session_id"].as_str().unwrap().to_owned();
    run_turn(
        &mut reopened,
        &fresh_sid,
        "visible-after-restart",
        "discover managed skill",
        &["skills_list", "skill_view", "skill_view"],
    )
    .await;
    {
        let state = provider.state.lock().unwrap();
        assert!(
            state
                .list_results
                .iter()
                .any(|row| row.to_string().contains("managed:aurora"))
        );
        assert!(
            state
                .view_results
                .iter()
                .any(|row| row.to_string().contains("Use the Aurora checklist"))
        );
        assert!(
            state
                .view_results
                .iter()
                .any(|row| row.to_string().contains(GUIDE.trim()))
        );
    }
    drop(reopened);

    // Stage an edit, reject that exact immutable review, and verify the
    // previously approved revision remains the one discovery exposes.
    let mut editor = Client::native(&gateway).await;
    let edited = editor
        .ok("session.create", json!({"title":"Rejected edit"}))
        .await;
    let edited_sid = edited["session_id"].as_str().unwrap().to_owned();
    run_turn(
        &mut editor,
        &edited_sid,
        "managed-edit",
        "stage edit",
        &["skill_manage"],
    )
    .await;
    let pending = private_request(home.path(), "skill.review.list", json!({}))
        .await
        .unwrap();
    let pending = pending["reviews"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["status"] == "pending")
        .unwrap()
        .clone();
    let edit_id = pending["id"].as_str().unwrap().to_owned();
    let edit_revision = pending["revision"].clone();
    let rejected = private_request(
        home.path(),
        "skill.review.reject",
        json!({
            "proposal_id":edit_id, "expected_revision":edit_revision,
        }),
    )
    .await
    .unwrap();
    assert_eq!(rejected["id"], edit_id);
    assert_eq!(rejected["status"], "rejected");
    drop(editor);
    provider.clear_reads();
    let mut after_reject = Client::native(&gateway).await;
    let session = after_reject
        .ok("session.create", json!({"title":"After reject"}))
        .await;
    let sid = session["session_id"].as_str().unwrap().to_owned();
    run_turn(
        &mut after_reject,
        &sid,
        "visible-after-reject",
        "discover managed skill",
        &["skills_list", "skill_view", "skill_view"],
    )
    .await;
    {
        let state = provider.state.lock().unwrap();
        assert!(
            state
                .view_results
                .iter()
                .any(|row| row.to_string().contains("Use the Aurora checklist"))
        );
        assert!(
            !state
                .view_results
                .iter()
                .any(|row| row.to_string().contains("updated Aurora checklist"))
        );
    }
    drop(after_reject);
    gateway.shutdown().await;
}

#[tokio::test]
async fn managed_skill_reviews_are_scoped_to_the_owned_bot_profile() {
    let provider = SkillProvider::start().await;
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    let bot = library.create_bot("Scope Bot", "", "", "").unwrap();
    let bot_home = library.bot_profile(&bot.name).unwrap();
    let bot_store = Store::new(&bot_home);
    let create = bot_store
        .propose(vec![Operation {
            name: "bot-aurora".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![FileEdit::Put {
                path: "SKILL.md".into(),
                content:
                    "---\nname: bot-aurora\ndescription: Bot-only procedure.\n---\n# Bot Aurora\n"
                        .into(),
            }],
        }])
        .unwrap();

    let gateway = start_gateway(home.path(), &provider).await;
    let default = private_request(home.path(), "skill.review.list", json!({}))
        .await
        .unwrap();
    assert!(default["reviews"].as_array().unwrap().is_empty());
    let scoped = private_request(home.path(), "skill.review.list", json!({"bot":bot.name}))
        .await
        .unwrap();
    assert_eq!(scoped["reviews"][0]["id"], create.id);
    assert_eq!(scoped["reviews"][0]["skills"], json!(["bot-aurora"]));

    let approved = private_request(
        home.path(),
        "skill.review.approve",
        json!({
            "bot":bot.name,
            "proposal_id":create.id,
            "expected_revision":create.revision,
        }),
    )
    .await
    .unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(bot_store.list(false).unwrap().len(), 1);
    assert!(
        private_request(home.path(), "skill.review.list", json!({}))
            .await
            .unwrap()["reviews"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Two immutable edits are both valid against revision 1. Resolving one
    // advances the bot skill; resolving the other must fail atomically with
    // stale_skill_revision, while the default profile remains untouched.
    let edit = |body: &str| Operation {
        name: "bot-aurora".into(),
        action: SkillAction::Edit,
        expected_revision: Some(1),
        files: vec![FileEdit::Put {
            path: "SKILL.md".into(),
            content: format!(
                "---\nname: bot-aurora\ndescription: Bot-only procedure.\n---\n# {body}\n"
            ),
        }],
    };
    let first = bot_store.propose(vec![edit("First edit")]).unwrap();
    let second = bot_store.propose(vec![edit("Second edit")]).unwrap();
    let first_approved = private_request(
        home.path(),
        "skill.review.approve",
        json!({
            "bot":bot.name,
            "proposal_id":first.id,
            "expected_revision":first.revision,
        }),
    )
    .await
    .unwrap();
    assert_eq!(first_approved["status"], "approved");
    let stale = private_request(
        home.path(),
        "skill.review.approve",
        json!({
            "bot":bot.name,
            "proposal_id":second.id,
            "expected_revision":second.revision,
        }),
    )
    .await
    .expect_err("a competing edit must become stale");
    assert_eq!(
        stale
            .downcast_ref::<ClientError>()
            .and_then(ClientError::reason),
        Some("stale_skill_revision")
    );
    assert!(
        private_request(home.path(), "skill.review.list", json!({}))
            .await
            .unwrap()["reviews"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(bot_store.list(false).unwrap()[0].revision, 2);
    gateway.shutdown().await;
}
