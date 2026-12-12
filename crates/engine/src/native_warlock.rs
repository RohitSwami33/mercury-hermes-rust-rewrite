use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_channel::Sender;
use mercury_warlock_tools as plugin;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    Event, ToolCall, request_approval,
    settings::{ProfileSettings, WarlockSettings},
};

static WORKERS: Semaphore = Semaphore::const_new(4);

pub(super) fn refresh_catalog(
    mut snapshot: crate::history::PromptSnapshot,
    live: &crate::history::PromptSnapshot,
    credentials: &[String],
) -> crate::history::PromptSnapshot {
    const OWNER: &str = "native-warlock";
    let owned = |catalog: &crate::history::PromptSnapshot, name: &str| {
        catalog.owners.get(name).is_some_and(|owner| owner == OWNER)
    };
    snapshot.tools.retain(|spec| {
        spec["function"]["name"].as_str().is_none_or(|name| {
            !owned(live, name) && snapshot.owners.get(name).is_none_or(|owner| owner != OWNER)
        })
    });
    snapshot
        .owners
        .retain(|name, owner| owner != OWNER && !owned(live, name));
    crate::prompt_snapshot::add_tools(
        &mut snapshot,
        OWNER,
        live.tools
            .iter()
            .filter(|spec| {
                spec["function"]["name"]
                    .as_str()
                    .is_some_and(|name| owned(live, name))
                    && crate::prompt_snapshot::safe_tool_definition(spec, credentials)
            })
            .cloned(),
    );
    snapshot
}

pub(super) struct Binding {
    workspace: Arc<plugin::Workspace>,
    settings: WarlockSettings,
    server: Option<tokio::sync::Mutex<Option<plugin::ManagedServer>>>,
}

pub(super) struct Turn {
    binding: Option<Arc<Binding>>,
    setup_error: Option<String>,
    settings: WarlockSettings,
}

impl Turn {
    pub(super) async fn open(
        cached: &mut Option<Arc<Binding>>,
        context: &crate::tools::Context,
        profile: &Path,
        settings: &ProfileSettings,
        interactive: bool,
    ) -> Option<Self> {
        let Some(selected) = settings
            .warlock
            .as_ref()
            .filter(|_| interactive && settings.warlock_available())
        else {
            *cached = None;
            return None;
        };
        let config = plugin::Configuration {
            bundle: selected.bundle.clone(),
            consumer_presets: selected.consumer_presets.clone(),
            embedding_endpoint: selected.embedding_endpoint.clone(),
        };
        let mut setup_error = None;
        if let Err(error) = context.verify_workspace() {
            *cached = None;
            setup_error = Some(error.to_string());
        } else {
            let current = if let Some(binding) = cached.as_ref()
                && binding.settings == *selected
                && binding.workspace.matches(context.workspace_root(), &config)
            {
                match &binding.server {
                    Some(server) => server
                        .lock()
                        .await
                        .as_ref()
                        .is_some_and(|server| !server.is_closed()),
                    None => true,
                }
            } else {
                false
            };
            if !current {
                *cached = None;
                match Self::bind(context, profile, selected, config).await {
                    Ok(binding) => *cached = Some(Arc::new(binding)),
                    Err(error) => setup_error = Some(format!("{error:#}")),
                }
            }
        }
        Some(Self {
            binding: cached.clone(),
            setup_error,
            settings: selected.clone(),
        })
    }

    async fn bind(
        context: &crate::tools::Context,
        profile: &Path,
        selected: &WarlockSettings,
        config: plugin::Configuration,
    ) -> Result<Binding> {
        let expected = selected.clone();
        let profile_path = profile.to_owned();
        let checkout = context.clone();
        let workspace = plugin::Workspace::open_with_access(
            context.workspace_root(),
            profile,
            config.clone(),
            move || checkout_granted(&profile_path, &expected, &checkout),
        )?;
        let server = if selected.use_mcp {
            let path = selected
                .mcp_executable
                .clone()
                .or_else(|| {
                    let executable = if cfg!(windows) {
                        "warlock-mcp.exe"
                    } else {
                        "warlock-mcp"
                    };
                    selected
                        .bundle
                        .as_ref()
                        .map(|bundle| bundle.join("bin").join(executable))
                })
                .context("Set the bundle or the warlock-mcp executable in the profile")?;
            let expected = selected.clone();
            let profile_path = profile.to_owned();
            let checkout = context.clone();
            let server = plugin::ManagedServer::connect(
                &path,
                context.workspace_root(),
                &profile.join("warlock"),
                &config,
                move || checkout_granted(&profile_path, &expected, &checkout),
            )
            .await
            .context(
                "Warlock MCP unavailable. Verify the executable or select native Warlock mode",
            )?;
            Some(tokio::sync::Mutex::new(Some(server)))
        } else {
            None
        };
        Ok(Binding {
            workspace,
            settings: selected.clone(),
            server,
        })
    }

    pub(super) fn tool_specs(&self) -> impl Iterator<Item = Value> + use<> {
        let ready = !self.settings.use_mcp || self.binding.is_some();
        plugin::tool_specs().filter(move |tool| {
            ready
                || matches!(
                    tool["function"]["name"].as_str(),
                    Some("warlock_help" | "warlock_status")
                )
        })
    }

    pub(super) fn allowed(&self, settings: &ProfileSettings) -> bool {
        settings.warlock_available() && settings.warlock.as_ref() == Some(&self.settings)
    }

    pub(super) async fn call(
        &self,
        call: &ToolCall,
        events: &Sender<Event>,
        context: &crate::tools::Context,
        profile: &Path,
        settings: &ProfileSettings,
        cancel: &CancellationToken,
    ) -> Result<(bool, Value)> {
        let args: serde_json::Map<String, Value> = match serde_json::from_str(&call.arguments) {
            Ok(args) => args,
            Err(error) => {
                return Ok((
                    false,
                    json!({"error":{"code":"invalid_arguments","message":error.to_string()}}),
                ));
            }
        };
        if call.name == "warlock_help" {
            let result = super::warlock_help(&Value::Object(args));
            return Ok((!result["error"].is_object(), result));
        }
        let Some(binding) = &self.binding else {
            if call.name == "warlock_status" && args.is_empty() {
                return Ok((true, json!({"configured":false,"setup":self.setup_error})));
            }
            return Ok((
                false,
                json!({"error":{"code":"setup_required","message":self.setup_error}}),
            ));
        };
        let server = binding.server.as_ref();
        let workspace = Arc::clone(&binding.workspace);
        let name = call.name.clone();
        let input = Value::Object(args.clone());
        let permit = WORKERS.acquire().await?;
        let prepared = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            workspace.prepare(&name, &input)
        })
        .await
        .context("Warlock validation worker stopped")?;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Ok((false, error.value())),
        };

        let review_call = prepared.approval().map(|review| ToolCall {
            arguments: review.to_string(),
            ..call.clone()
        });
        let local_prompt = match (server, &review_call) {
            (Some(_), Some(_)) => false,
            (_, review) => review.is_some() || settings.needs_approval(&call.name, false, false),
        };
        if local_prompt {
            let prompt = review_call.clone().unwrap_or_else(|| call.clone());
            if !request_approval(prompt, events, settings.approval_timeout).await? {
                return Ok((
                    false,
                    json!({"error":{"code":"approval_required","message":"Warlock approval declined or expired."}}),
                ));
            }
        }

        let current = ProfileSettings::load(profile)?;
        if !self.allowed(&current) || context.verify_workspace().is_err() {
            return Ok((false, super::unavailable_tool()));
        }
        let output_limit = current.tool_output_bytes.min(48_000);
        let context = context.clone();
        let profile = profile.to_owned();
        let authorization = self.settings.clone();
        let cancellation = cancel.clone();

        if let Some(server) = server {
            let approval = review_call.map(|review_call| {
                let events = events.clone();
                let timeout = settings.approval_timeout.min(60);
                plugin::Approval::new(
                    &call.name,
                    prepared.approval().expect("reviewed Warlock operation"),
                    async move {
                        confirm_mcp_review(review_call, &events, timeout, &cancellation, || {
                            checkout_granted(&profile, &authorization, &context)
                        })
                        .await
                    },
                )
            });
            let mut connection = server.lock().await;
            let Some(mut sidecar) = connection.take() else {
                return Ok((false, super::unavailable_tool()));
            };
            // A cancelled or failed call drops this connection. The next turn can
            // start another process, while the original call remains settled once.
            return Ok(match sidecar.call(&call.name, args, approval).await {
                Ok((success, value)) => {
                    *connection = Some(sidecar);
                    (success, plugin::bounded_result(value, output_limit))
                }
                Err(error) => (
                    false,
                    json!({"error":{"code":"mcp_unavailable","message":error.to_string()}}),
                ),
            });
        }

        let permit = WORKERS.acquire().await?;
        let output = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match prepared.execute_with_cancel(true, || cancellation.is_cancelled()) {
                Ok(value) => (true, plugin::bounded_result(value, output_limit)),
                Err(error) => (false, error.value()),
            }
        })
        .await
        .context("Warlock operation worker stopped")?;
        Ok(output)
    }
}

async fn confirm_mcp_review(
    review: ToolCall,
    events: &Sender<Event>,
    timeout: u64,
    cancel: &CancellationToken,
    granted: impl Fn() -> bool,
) -> bool {
    if !granted() {
        return false;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        decision = request_approval(review, events, timeout) => {
            decision.unwrap_or(false) && !cancel.is_cancelled() && granted()
        }
    }
}

fn checkout_granted(
    profile: &Path,
    expected: &WarlockSettings,
    context: &crate::tools::Context,
) -> bool {
    profile_grants(profile, expected) && context.verify_workspace().is_ok()
}

fn profile_grants(profile: &Path, expected: &WarlockSettings) -> bool {
    ProfileSettings::load(profile).is_ok_and(|settings| {
        settings.warlock_available() && settings.warlock.as_ref() == Some(expected)
    })
}

pub(super) fn skill_view(args: &Value) -> Option<Result<Value>> {
    let name = args["name"].as_str()?.strip_prefix("warlock:")?;
    Some((|| {
        let skill = plugin::skills()
            .iter()
            .find(|skill| skill.name == name)
            .context("Unknown Warlock skill")?;
        if let Some(path) = args["file_path"].as_str() {
            anyhow::ensure!(
                crate::tools::local_path(path)? == Path::new("SKILL.md"),
                "A supporting file for this bundled skill is unavailable"
            );
        }
        let offset = args["offset"].as_u64().unwrap_or(1);
        let limit = args["limit"].as_u64().unwrap_or(200);
        anyhow::ensure!(
            offset > 0 && (1..=2000).contains(&limit),
            "Invalid skill page"
        );
        let total = skill.document.lines().count() as u64;
        let mut page = String::new();
        let mut count = 0;
        for (index, line) in skill
            .document
            .lines()
            .enumerate()
            .skip(offset.saturating_sub(1) as usize)
            .take(limit as usize)
        {
            use std::fmt::Write;
            writeln!(page, "{}|{line}", index + 1)?;
            count += 1;
        }
        let next = offset.saturating_add(count);
        Ok(
            json!({"id":format!("warlock:{}", skill.name), "name":skill.name, "description":skill.description,
            "content":page, "offset":offset, "lines_returned":count, "total_lines":total,
            "next_offset":(next <= total).then_some(next), "truncated":next <= total}),
        )
    })())
}

pub(super) fn add_skills(profile: &Path, args: &Value, value: &mut Value) {
    const CATEGORY: &str = "warlock";
    if args["category"]
        .as_str()
        .is_some_and(|category| !category.eq_ignore_ascii_case(CATEGORY))
    {
        return;
    }
    if let Some(skills) = value["skills"].as_array_mut() {
        let limit = crate::managed_skills::description_limit(profile);
        skills.extend(plugin::skills().iter().map(|skill| {
            json!({
                "id":format!("warlock:{}",skill.name), "name":skill.name,
                "description":crate::managed_skills::clip_description(skill.description, limit),
                "category":CATEGORY, "source":"warlock"
            })
        }));
    }
}

#[cfg(test)]
mod tests;
