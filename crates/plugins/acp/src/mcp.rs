//! Editor-supplied stdio servers run here, outside the profile owner. A turn
//! owns the children and its in-flight exchanges. Neither is reused on retry.
use crate::wire;
use anyhow::{Context, Result, ensure};
use mercury_gateway_core::client::ServerResponse;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::BufReader,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    task::JoinSet,
    time::timeout,
};

#[derive(Clone, Deserialize, Serialize)]
pub struct Server {
    name: String,
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<Variable>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Variable {
    name: String,
    value: String,
}

pub fn parse(params: &Value, allowed: bool) -> Result<Vec<Server>> {
    let servers: Vec<Server> =
        serde_json::from_value(params.get("mcpServers").cloned().unwrap_or(json!([])))?;
    ensure!(servers.is_empty() || allowed, "Editor MCP is disabled");
    ensure!(servers.len() <= 8, "Too many servers");
    let mut names = BTreeSet::new();
    for s in &servers {
        ensure!(
            s.kind.as_deref().unwrap_or("stdio") == "stdio",
            "Only stdio is supported"
        );
        ensure!(
            s.command.is_absolute() && s.command.is_file(),
            "Use an absolute MCP executable"
        );
        ensure!(
            (1..=20).contains(&s.name.len())
                && s.name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Invalid server name"
        );
        ensure!(names.insert(&s.name), "Duplicate server name");
        for var in &s.env {
            ensure!(
                !var.name.is_empty() && !var.name.contains(['=', '\0']),
                "Invalid variable"
            );
        }
    }
    Ok(servers)
}

pub fn descriptors(servers: &[Server], session: &str) -> Result<Vec<Value>> {
    let (_, tag) = session
        .rsplit_once('.')
        .context("Invalid session binding")?;
    Ok(servers
        .iter()
        .map(|s| json!({"name":s.name,"fingerprint":hex::encode(ring::digest::digest(&ring::digest::SHA256,tag.as_bytes()))}))
        .collect())
}

pub struct Tools {
    children: BTreeMap<String, Arc<Mutex<Connection>>>,
    tasks: JoinSet<()>,
}

impl Tools {
    pub fn new(servers: &[Server], cwd: &Path) -> Self {
        let children = servers
            .iter()
            .map(|server| {
                let connection = Connection {
                    config: Some(server.clone()),
                    cwd: cwd.into(),
                    child: None,
                };
                (server.name.clone(), Arc::new(Mutex::new(connection)))
            })
            .collect();
        Self {
            children,
            tasks: JoinSet::new(),
        }
    }

    pub fn forward(&mut self, params: &Value, response: ServerResponse) -> Result<()> {
        let worker = self
            .children
            .get(wire::field(params, "server")?)
            .context("Unknown MCP server")?
            .clone();
        let method = wire::field(params, "method")?.to_owned();
        ensure!(
            matches!(method.as_str(), "tools/list" | "tools/call"),
            "Unsupported client tool request"
        );
        let args = params["params"].clone();
        while self.tasks.try_join_next().is_some() {}
        ensure!(self.tasks.len() < 8, "Too many client requests");
        self.tasks.spawn(async move {
            let mut child = worker.lock().await;
            match timeout(Duration::from_secs(50), child.exchange(&method, args)).await {
                Ok(Ok(result)) => {
                    let _ = response.respond(result);
                }
                _ => {
                    child.child.take();
                    let _ = response.fail(-32603, "Editor tool failed");
                }
            }
        });
        Ok(())
    }
}

// Start a process only after the native owner admits this turn and checks
// the profile's MCP switch. Cancellation drops the joining task and child.
struct Connection {
    config: Option<Server>,
    cwd: PathBuf,
    child: Option<Worker>,
}

impl Connection {
    async fn exchange(&mut self, method: &str, args: Value) -> Result<Value> {
        if let Some(config) = self.config.take() {
            ensure!(
                method == "tools/list",
                "Discover client tools before calling them"
            );
            let child =
                timeout(Duration::from_secs(10), Worker::launch(&config, &self.cwd)).await??;
            self.child = Some(child);
        }
        self.child
            .as_mut()
            .context("Server disconnected")?
            .exchange(method, args)
            .await
    }
}

struct Worker {
    _process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Worker {
    async fn launch(server: &Server, cwd: &Path) -> Result<Self> {
        let mut process = Command::new(&server.command)
            .args(&server.args)
            .current_dir(cwd)
            .env_clear()
            .envs(server.env.iter().map(|v| (&v.name, &v.value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let input = process.stdin.take().context("Missing MCP input")?;
        let output = BufReader::new(process.stdout.take().context("Missing MCP output")?);
        let mut worker = Self {
            _process: process,
            input,
            output,
        };
        let hello = worker
            .exchange(
                "initialize",
                json!({
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"mercury","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        ensure!(
            matches!(
                hello["protocolVersion"].as_str(),
                Some("2025-06-18" | "2025-03-26" | "2024-11-05")
            ) && hello["capabilities"]["tools"].is_object(),
            "MCP tool capability required"
        );
        wire::write(
            &mut worker.input,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await?;
        Ok(worker)
    }

    async fn exchange(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        wire::write(
            &mut self.input,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await?;
        loop {
            let line = wire::read(&mut self.output)
                .await?
                .context("MCP server closed")?;
            let frame: Value = serde_json::from_slice(&line)?;
            ensure!(frame["jsonrpc"] == "2.0", "Invalid MCP frame");
            if frame.get("method").is_some() {
                if let Some(id) = frame.get("id") {
                    wire::write(
                        &mut self.input,
                        &wire::error(id, -32601, "Unsupported request"),
                    )
                    .await?;
                }
                continue;
            }
            ensure!(
                frame["id"] == id && frame.get("error").is_none(),
                "Invalid or failed MCP reply"
            );
            return frame.get("result").cloned().context("Missing MCP result");
        }
    }
}
