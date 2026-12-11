use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use process_wrap::tokio::CommandWrap;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig, ElicitRequestParams,
    ElicitResult, ElicitationAction, ElicitationCapability, FormElicitationCapability,
    Implementation, JsonObject, ListToolsResult, ProtocolVersion,
};
use rmcp::service::{RequestContext, RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ClientHandler, ErrorData, ServiceExt};
use serde_json::{Value, json};
use tokio_util::task::AbortOnDropHandle;

use warlock_operations::{Configuration, TOOLSET_VERSION, approval_message, catalog};

pub struct Approval {
    message: String,
    decision: Pin<Box<dyn Future<Output = bool> + Send>>,
    accepted: Arc<AtomicBool>,
}

impl Approval {
    pub fn new(
        tool: &str,
        review: &Value,
        decision: impl Future<Output = bool> + Send + 'static,
    ) -> Self {
        Self {
            message: approval_message(tool, review),
            decision: Box::pin(decision),
            accepted: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[derive(Default)]
struct Client {
    // The owner serializes calls. Consume the approval on the first matching form.
    pending: Mutex<Option<Approval>>,
}

impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        let mut capabilities = ClientCapabilities::default();
        let mut elicitation = ElicitationCapability::new();
        elicitation.form = Some(FormElicitationCapability::new());
        capabilities.elicitation = Some(elicitation);
        ClientConfig::new(
            capabilities,
            Implementation::new("mercury-warlock", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let declined = || ElicitResult::new(ElicitationAction::Decline);
        let ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } = request
        else {
            return Ok(declined());
        };
        if !requested_schema.properties.is_empty()
            || requested_schema
                .required
                .as_ref()
                .is_some_and(|fields| !fields.is_empty())
        {
            return Ok(declined());
        }
        let pending = {
            let mut pending = self.pending.lock().expect("Warlock approval slot");
            if pending
                .as_ref()
                .is_some_and(|approval| approval.message == message)
            {
                pending.take()
            } else {
                None
            }
        };
        let Some(approval) = pending else {
            return Ok(declined());
        };
        let approved = tokio::select! {
            biased;
            _ = context.ct.cancelled() => false,
            decision = approval.decision => decision,
        };
        if approved {
            approval.accepted.store(true, Ordering::Release);
            Ok(ElicitResult::new(ElicitationAction::Accept).with_content(json!({})))
        } else {
            Ok(declined())
        }
    }
}

pub struct ManagedServer {
    service: RunningService<RoleClient, Client>,
    granted: Arc<dyn Fn() -> bool + Send + Sync>,
    watch_grant: Option<AbortOnDropHandle<()>>,
}

impl ManagedServer {
    pub async fn connect(
        executable: &Path,
        checkout: &Path,
        data_dir: &Path,
        config: &Configuration,
        granted: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(granted(), "The Warlock MCP checkout grant ended.");
        ensure!(
            executable.is_absolute() && executable.is_file(),
            "Set a matching warlock-mcp executable or select native Warlock mode."
        );
        let mut command = tokio::process::Command::new(executable);
        command
            .current_dir(checkout)
            .env_clear()
            .envs(std::env::vars_os().filter(|(key, _)| {
                const TOOL_ENV: &[&str] = &[
                    "PATH",
                    "SYSTEMROOT",
                    "WINDIR",
                    "COMSPEC",
                    "PATHEXT",
                    "HOME",
                    "USERPROFILE",
                    "TMP",
                    "TEMP",
                    "TMPDIR",
                    "LANG",
                    "LC_ALL",
                    "CARGO_HOME",
                    "RUSTUP_HOME",
                    "JAVA_HOME",
                    "DOTNET_ROOT",
                    "GOROOT",
                    "GOPATH",
                ];
                TOOL_ENV
                    .iter()
                    .any(|name| key.to_string_lossy().eq_ignore_ascii_case(name))
            }))
            .arg("--repo")
            .arg(checkout)
            .arg("--data-dir")
            .arg(data_dir);
        if let Some(bundle) = &config.bundle {
            command.arg("--bundle").arg(bundle);
        }
        if let Some(presets) = &config.consumer_presets {
            command.arg("--consumer-presets").arg(presets);
        }
        if let Some(endpoint) = &config.embedding_endpoint {
            command.arg("--embedding-endpoint").arg(endpoint);
        }
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut command = CommandWrap::from(command);
        #[cfg(windows)]
        command.wrap(process_wrap::tokio::JobObject);
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        command.wrap(process_wrap::tokio::KillOnDrop);
        let transport = TokioChildProcess::builder(command)
            .stderr(std::process::Stdio::null())
            .max_line_length(4_194_304)
            .spawn()?
            .0;
        let service =
            tokio::time::timeout(Duration::from_secs(10), Client::default().serve(transport))
                .await
                .context("Warlock MCP initialization timed out")??;
        let info = service
            .peer_info()
            .context("Missing Warlock MCP server identity")?;
        verify_peer(&info.protocol_version, info.server_info.as_ref())?;
        let tools = tokio::time::timeout(Duration::from_secs(10), service.list_tools(None))
            .await
            .context("Warlock MCP tool discovery timed out")??;
        verify_tools(&tools)?;
        ensure!(
            granted(),
            "The Warlock MCP checkout grant ended during discovery."
        );
        Ok(Self {
            service,
            granted: Arc::new(granted),
            watch_grant: None,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.service.is_closed()
    }

    pub async fn call(
        &mut self,
        name: &str,
        args: JsonObject,
        approval: Option<Approval>,
    ) -> Result<(bool, Value)> {
        ensure!((self.granted)(), "The Warlock MCP checkout grant ended.");
        let accepted = approval
            .as_ref()
            .map(|approval| Arc::clone(&approval.accepted));
        *self
            .service
            .service()
            .pending
            .lock()
            .expect("Warlock approval slot") = approval;
        let response = tokio::time::timeout(
            Duration::from_secs(900),
            self.service
                .call_tool_once(CallToolRequestParams::new(name.to_owned()).with_arguments(args)),
        )
        .await;
        self.service
            .service()
            .pending
            .lock()
            .expect("Warlock approval slot")
            .take();
        let CallToolResponse::Complete(response) =
            response.context("Warlock MCP tool timed out")??
        else {
            anyhow::bail!("Unexpected Warlock MCP result type");
        };
        let success = !response.is_error.unwrap_or(false);
        ensure!(
            !success || accepted.is_none_or(|flag| flag.load(Ordering::Acquire)),
            "Warlock MCP reported success without the required approval"
        );
        let value = response
            .structured_content
            .context("Warlock MCP result is missing structured content")?;
        ensure!(value.is_object(), "Invalid Warlock MCP structured result");
        if success {
            match name {
                "warlock_lexicon_watch_start"
                    if value["running"] == true && self.watch_grant.is_none() =>
                {
                    let grant = Arc::clone(&self.granted);
                    let cancel = self.service.cancellation_token();
                    self.watch_grant = Some(AbortOnDropHandle::new(tokio::spawn(async move {
                        while grant() {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        cancel.cancel();
                    })));
                }
                "warlock_lexicon_watch_stop" => self.watch_grant = None,
                _ => {}
            }
        }
        Ok((success, value))
    }
}

fn verify_peer(version: &ProtocolVersion, identity: Option<&Implementation>) -> Result<()> {
    ensure!(
        *version == ProtocolVersion::V_2025_11_25
            && identity.is_some_and(|identity| {
                identity.name == "warlock" && identity.version == TOOLSET_VERSION
            }),
        "Warlock MCP protocol or catalog version mismatch"
    );
    Ok(())
}

fn verify_tools(tools: &ListToolsResult) -> Result<()> {
    ensure!(
        tools.next_cursor.is_none()
            && tools.tools.len() == catalog().len()
            && catalog()
                .iter()
                .all(|definition| tools.tools.iter().any(|tool| {
                    tool.name == definition.name
                        && tool.description.as_deref() == Some(definition.description.as_str())
                        && definition.input_schema.as_object() == Some(tool.input_schema.as_ref())
                })),
        "Warlock MCP tool schemas differ from the linked Warlock catalog"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
