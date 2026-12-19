use crate::{
    identity::Identity,
    mcp::{self, Server, Tools},
    turn::Turn,
    updates,
    wire::{error, field, reply},
};
use anyhow::{Context, Result, ensure};
use mercury_gateway_core::client::{GatewayClient, ServerResponse};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub(crate) trait Owner {
    async fn call(&self, method: &str, params: Value) -> Result<Value>;
}

impl Owner for &GatewayClient {
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        Ok(self.request(method, params).await?)
    }
}

struct Project {
    native: String,
    cwd: PathBuf,
    servers: Vec<Server>,
}

pub(crate) struct Editor<C> {
    owner: C,
    instance: String,
    identity: Identity,
    allow_mcp: bool,
    initialized: bool,
    projects: BTreeMap<String, Project>,
    pending: BTreeMap<PathBuf, Value>,
    turns: BTreeMap<String, Turn>,
}

impl<C: Owner> Editor<C> {
    pub async fn new(owner: C, root: &Path, allow_mcp: bool) -> Result<Self> {
        let capabilities = owner.call("gateway.capabilities", json!({})).await?;
        ensure!(
            capabilities["client_mcp"] == true,
            "Use an updated private profile owner"
        );
        let description = owner.call("runtime.describe", json!({})).await?;
        Ok(Self {
            instance: field(&description, "instance_id")?.into(),
            identity: Identity::open(root)?,
            owner,
            allow_mcp,
            initialized: false,
            projects: BTreeMap::new(),
            pending: BTreeMap::new(),
            turns: BTreeMap::new(),
        })
    }

    pub async fn receive(&mut self, frame: Value) -> Result<Vec<Value>> {
        let id = &frame["id"];
        if frame["jsonrpc"] != "2.0" {
            return Ok(vec![error(&Value::Null, -32600, "Expected JSON-RPC 2.0")]);
        }
        let Some(method) = frame["method"].as_str() else {
            self.decide(&frame).await?;
            return Ok(Vec::new());
        };
        let params = &frame["params"];
        if id.is_null() {
            if method == "session/cancel" {
                self.cancel(params).await?;
            }
            return Ok(Vec::new());
        }
        if !(id.is_string() || id.is_number()) {
            return Ok(vec![error(&Value::Null, -32600, "Invalid request ID")]);
        }
        if method == "initialize" {
            if self.initialized || !params["protocolVersion"].is_u64() {
                return Ok(vec![error(
                    id,
                    -32602,
                    "Initialize once with the ACP protocol version",
                )]);
            }
            self.initialized = true;
            return Ok(vec![crate::initialize(id)]);
        }
        if !self.initialized {
            return Ok(vec![error(
                id,
                -32002,
                "Initialize before opening a session",
            )]);
        }
        let result = match method {
            "session/new" => self.open(id, params, false).await,
            "session/load" => self.open(id, params, true).await,
            "session/prompt" => self.prompt(id, params).await,
            _ => return Ok(vec![error(id, -32601, "Unknown method")]),
        };
        // The underlying owner and MCP errors may identify a private path or command.
        Ok(result.unwrap_or_else(|_| {
            vec![error(
                id,
                -32602,
                "Check the session, workspace, prompt and MCP configuration",
            )]
        }))
    }

    async fn open(&mut self, id: &Value, params: &Value, load: bool) -> Result<Vec<Value>> {
        let raw = Path::new(field(params, "cwd")?);
        ensure!(
            raw.is_absolute() && raw.is_dir(),
            "Use an absolute workspace directory"
        );
        let cwd = raw.canonicalize()?;
        let servers = mcp::parse(params, self.allow_mcp)?;
        let (native, session) = if load {
            let session = field(params, "sessionId")?;
            let native = self.identity.verify(session, &cwd, &servers)?;
            ensure!(!self.turns.contains_key(native), "Session is active");
            (native.to_owned(), session.to_owned())
        } else {
            let native = self.create(&cwd).await?;
            let session = self.identity.issue(&native, &cwd, &servers)?;
            (native, session)
        };
        let snapshot = self.snapshot(&native, &cwd, load).await?;
        let mut results = if load {
            updates::replay(&session, &snapshot)?
        } else {
            Vec::new()
        };
        results.push(reply(
            id,
            if load {
                json!({})
            } else {
                json!({"sessionId":session})
            },
        ));
        if !load {
            self.pending.remove(&cwd);
        }
        self.projects.insert(
            session,
            Project {
                native,
                cwd,
                servers,
            },
        );
        Ok(results)
    }

    async fn create(&mut self, cwd: &Path) -> Result<String> {
        // Keep the creation identity until cwd setup and the initial snapshot
        // succeed. Retrying a failed setup asks the owner for the same chat.
        let options = if let Some(options) = self.pending.get(cwd) {
            options.clone()
        } else {
            let project = self.owner.call("projects.for_cwd", json!({"cwd":cwd})).await?;
            let mut options = json!({"source":"acp","cwd":cwd,"request_id":uuid::Uuid::new_v4().to_string()});
            if let Some(id) = project["project"]["id"].as_str() {
                options["project_id"] = json!(id);
            }
            self.pending.insert(cwd.to_owned(), options.clone());
            options
        };
        let session = self.owner.call("session.create", options).await?;
        let native = field(&session, "session_id")?;
        // An existing project's root can be above the editor's selected subfolder.
        self.owner
            .call("session.cwd.set", json!({"session_id":native,"cwd":cwd}))
            .await?;
        Ok(native.to_owned())
    }

    async fn snapshot(&self, native: &str, cwd: &Path, history: bool) -> Result<Value> {
        let snapshot = self
            .owner
            .call(
                "session.resume",
                json!({"session_id":native,"omit_messages":!history}),
            )
            .await?;
        ensure!(
            snapshot["session_id"] == native && snapshot["running"] == false,
            "Session already active"
        );
        ensure!(
            Path::new(field(&snapshot["info"], "cwd")?) == cwd,
            "Workspace changed"
        );
        Ok(snapshot)
    }

    async fn prompt(&mut self, id: &Value, params: &Value) -> Result<Vec<Value>> {
        let session = field(params, "sessionId")?;
        let project = self
            .projects
            .get(session)
            .context("Load the session first")?;
        let native = &project.native;
        ensure!(
            !self.turns.contains_key(native),
            "Only one prompt per session"
        );
        let text = prompt_text(params)?;
        let current = self.snapshot(native, &project.cwd, false).await?;
        let tools = Tools::new(&project.servers, &project.cwd);
        let submission = uuid::Uuid::new_v4().to_string();
        let receipt = self
            .owner
            .call(
                "prompt.submit",
                json!({
                    "session_id":native, "text":text, "submission_id":submission,
                    "expected_instance_id":self.instance, "expected_revision":current["revision"],
                    "expected_generation":current["execution_generation"],
                    "client_mcp":mcp::descriptors(&project.servers,session)?
                }),
            )
            .await?;
        let admission = field(&receipt, "admission_id")?.to_owned();
        self.turns.insert(
            native.clone(),
            Turn {
                request: id.clone(),
                session: session.into(),
                submission,
                admission,
                decisions: BTreeMap::new(),
                streamed: false,
                tools: Some(tools),
            },
        );
        Ok(Vec::new())
    }

    async fn cancel(&mut self, params: &Value) -> Result<()> {
        if let Some(project) = params["sessionId"]
            .as_str()
            .and_then(|s| self.projects.get(s))
            && let Some(turn) = self.turns.get_mut(&project.native)
            && turn.tools.is_some()
        {
            turn.cancel();
            self.owner
                .call(
                    "prompt.cancel",
                    json!({"session_id":project.native,"admission_id":turn.admission}),
                )
                .await?;
        }
        Ok(())
    }

    async fn decide(&mut self, frame: &Value) -> Result<()> {
        let Some(id) = frame["id"].as_str() else {
            return Ok(());
        };
        for (session, turn) in &mut self.turns {
            if let Some(generation) = turn.decisions.remove(id) {
                let outcome = &frame["result"]["outcome"];
                let allow = frame.get("error").is_none()
                    && outcome["outcome"] == "selected"
                    && outcome["optionId"] == "once";
                // A prompt can settle while the editor is answering. The
                // response must not terminate the other editor sessions.
                let _ = self.owner
                    .call(
                        "approval.respond",
                        json!({"session_id":session,"prompt_id":id,
                    "execution_generation":generation,"choice":if allow {"once"} else {"deny"}}),
                    )
                    .await;
                break;
            }
        }
        Ok(())
    }

    pub fn tool(&mut self, params: &Value, response: ServerResponse) -> Result<()> {
        let turn = self
            .turns
            .get_mut(field(params, "session_id")?)
            .context("No active turn")?;
        ensure!(
            params["submission_id"] == turn.submission,
            "Submission changed"
        );
        turn.tools
            .as_mut()
            .context("Turn cancelled")?
            .forward(params, response)
    }

    pub fn event(&mut self, event: &Value) -> Result<Vec<Value>> {
        let kind = field(event, "type")?;
        ensure!(
            kind != "session.replay_gap",
            "Reload the editor session after a replay gap"
        );
        let Some(native) = event["session_id"].as_str() else {
            return Ok(Vec::new());
        };
        let Some(turn) = self.turns.get_mut(native) else {
            return Ok(Vec::new());
        };
        if event["admission_id"] != turn.admission {
            return Ok(Vec::new());
        }
        if kind == "message.complete" {
            let turn = self.turns.remove(native).context("Missing turn")?;
            return Ok(turn.complete(&event["payload"]));
        }
        turn.progress(kind, &event["payload"])
    }
}

fn prompt_text(params: &Value) -> Result<String> {
    let mut chunks = Vec::new();
    for block in params["prompt"].as_array().context("Missing prompt")? {
        ensure!(block["type"] == "text", "Only text prompts are supported");
        chunks.push(field(block, "text")?);
    }
    let text = chunks.join("\n");
    ensure!(!text.trim().is_empty(), "Empty prompt");
    Ok(text)
}
